//! Tagging a collection from the Collections tab (#366).
//!
//! `t` on a collection opens a [`TagPicker`]: every tag in the collection's
//! repo, with the ones already on the collection checked. Typing filters the
//! list; when nothing matches the typed name exactly, a `+ Create` row offers
//! it as a new tag. `Space` toggles, `Enter` saves (first checking the
//! highlighted row if a name was typed) and `Esc` throws the changes away.
//!
//! Saving writes only the difference. Removing a tag from a collection never
//! deletes the tag: it stays on the Tags tab (dimmed once nothing uses it).

use std::collections::BTreeSet;
use std::path::PathBuf;

use codemark_core::engine::tag::{normalize_tag, validate_tag_name};
use codemark_core::storage::db::Database;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Widget};

use super::tag_manager::StaleEmbeddings;
use super::{BrowserLayout, ContentTab};

/// One row of the picker list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagRow {
    /// An existing tag (or one created in this session of the picker).
    Tag(String),
    /// Offer the typed name as a new tag.
    Create(String),
}

/// What a key press in the [`TagPicker`] asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagPickerOutcome {
    Continue,
    Cancel,
    Save,
}

/// A modal, filterable tag checklist for one collection.
#[derive(Debug, Clone)]
pub struct TagPicker {
    pub collection_id: String,
    pub collection_name: String,
    /// The database holding the collection, pinned when the picker opens so
    /// the save lands there even if the repo scope changes meanwhile.
    pub db_path: PathBuf,
    /// Every tag the picker offers, sorted.
    tags: Vec<String>,
    /// Tags on the collection when the picker opened.
    original: BTreeSet<String>,
    checked: BTreeSet<String>,
    /// Names typed as new tags in this session (the rest are picked from
    /// the registry, and saving checks they still exist).
    created: BTreeSet<String>,
    /// Tags the user toggled with Space, so Enter doesn't undo an uncheck.
    toggled: BTreeSet<String>,
    filter: String,
    /// Index into [`Self::rows`].
    selected: usize,
}

impl TagPicker {
    pub fn new(
        collection_id: String,
        collection_name: String,
        db_path: PathBuf,
        all_tags: Vec<String>,
        on_collection: Vec<String>,
    ) -> Self {
        let original: BTreeSet<String> = on_collection.into_iter().collect();
        // A tag on the collection may be missing from the tags table (tags
        // derived at publish time are never registered); offer it anyway.
        let tags: BTreeSet<String> = all_tags.into_iter().chain(original.iter().cloned()).collect();
        Self {
            collection_id,
            collection_name,
            db_path,
            tags: tags.into_iter().collect(),
            checked: original.clone(),
            original,
            created: BTreeSet::new(),
            toggled: BTreeSet::new(),
            filter: String::new(),
            selected: 0,
        }
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn is_checked(&self, tag: &str) -> bool {
        self.checked.contains(tag)
    }

    /// Tags matching the filter, substring matches before subsequence
    /// matches, then a `Create` row if the typed name is a new, valid tag.
    pub fn rows(&self) -> Vec<TagRow> {
        let needle = normalize_tag(&self.filter);
        let mut ranked: Vec<(u8, &String)> = self
            .tags
            .iter()
            .filter_map(|t| {
                if t.contains(&needle) {
                    Some((0, t))
                } else if is_subsequence(&needle, t) {
                    Some((1, t))
                } else {
                    None
                }
            })
            .collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        let mut rows: Vec<TagRow> =
            ranked.into_iter().map(|(_, t)| TagRow::Tag(t.clone())).collect();
        if let Ok(name) = validate_tag_name(&self.filter)
            && !self.tags.contains(&name)
        {
            rows.push(TagRow::Create(name));
        }
        rows
    }

    pub fn selected_row(&self) -> Option<TagRow> {
        self.rows().into_iter().nth(self.selected)
    }

    /// Whether `tag` was typed as a new tag rather than picked.
    pub fn is_created(&self, tag: &str) -> bool {
        self.created.contains(tag)
    }

    /// Tags to apply and to remove on save.
    pub fn changes(&self) -> (Vec<String>, Vec<String>) {
        let added = self.checked.difference(&self.original).cloned().collect();
        let removed = self.original.difference(&self.checked).cloned().collect();
        (added, removed)
    }

    /// Append typed or pasted text to the filter. Whitespace can't be part
    /// of a tag, so it is dropped.
    pub fn push_str(&mut self, s: &str) {
        self.filter.extend(s.chars().filter(|c| !c.is_control() && !c.is_whitespace()));
        self.selected = 0;
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> TagPickerOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let count = self.rows().len();
        match key.code {
            KeyCode::Esc => return TagPickerOutcome::Cancel,
            KeyCode::Enter => {
                // Typing a name and pressing Enter applies it: check the
                // highlighted row (creating it if it's new) before saving.
                if !self.filter.is_empty() {
                    self.check_selected();
                }
                return TagPickerOutcome::Save;
            }
            KeyCode::Char(' ') => self.toggle_selected(),
            KeyCode::Up | KeyCode::BackTab => self.move_selection(-1, count),
            KeyCode::Down | KeyCode::Tab => self.move_selection(1, count),
            KeyCode::Char('p') if ctrl => self.move_selection(-1, count),
            KeyCode::Char('n') if ctrl => self.move_selection(1, count),
            KeyCode::Char('u') if ctrl => {
                self.filter.clear();
                self.selected = 0;
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.selected = 0;
            }
            KeyCode::Char(c) if !ctrl => self.push_str(&c.to_string()),
            _ => {}
        }
        TagPickerOutcome::Continue
    }

    /// Check the highlighted row without ever unchecking it, unless the user
    /// already toggled it: then their choice stands.
    fn check_selected(&mut self) {
        match self.selected_row() {
            Some(TagRow::Tag(t)) => {
                if !self.toggled.contains(&t) {
                    self.checked.insert(t);
                }
            }
            Some(TagRow::Create(_)) => self.toggle_selected(),
            None => {}
        }
    }

    fn toggle_selected(&mut self) {
        match self.selected_row() {
            Some(TagRow::Tag(t)) => {
                if !self.checked.remove(&t) {
                    self.checked.insert(t.clone());
                }
                self.toggled.insert(t);
            }
            Some(TagRow::Create(name)) => {
                self.created.insert(name.clone());
                // Offer it like any other tag from now on, checked, and clear
                // the filter so the full list comes back with it selected.
                let pos = self.tags.binary_search(&name).unwrap_or_else(|p| p);
                self.tags.insert(pos, name.clone());
                self.checked.insert(name.clone());
                self.filter.clear();
                self.selected =
                    self.rows().iter().position(|r| *r == TagRow::Tag(name.clone())).unwrap_or(0);
            }
            None => {}
        }
    }

    fn move_selection(&mut self, delta: isize, count: usize) {
        if count == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(count as isize) as usize;
    }
}

fn is_subsequence(needle: &str, hay: &str) -> bool {
    let mut hay = hay.chars();
    needle.chars().all(|c| hay.any(|h| h == c))
}

impl BrowserLayout {
    /// `t` on the Collections tab: open the tag picker for the selected
    /// collection. `None` when not on the Collections tab or nothing is
    /// selected, so the key falls through.
    pub(super) fn open_tag_picker(&mut self) -> Option<bool> {
        if !matches!(self.active_content_tab(), Some(ContentTab::Collections)) {
            return None;
        }
        let (id, name, repo_root) =
            self.left_pane.content_panel.active_panel().and_then(|panel| panel.selected()).map(
                |s| (s.user_data.clone(), s.text().to_string(), s.repo_root().map(str::to_string)),
            )?;
        let db = self.workspace.db_for(repo_root.as_deref());
        let found = match &id {
            Some(id) => db.get_collection_by_id(id),
            None => db.get_collection_by_name(&name),
        };
        let collection = match found {
            Ok(Some(c)) => c,
            Ok(None) => {
                self.notify(false, format!("Collection \"{name}\" not found"));
                return Some(true);
            }
            Err(e) => {
                self.notify(false, format!("Can't read collection \"{name}\": {e}"));
                return Some(true);
            }
        };
        let read = db.list_tags_with_usage().and_then(|all| {
            let on = db.list_tags_for_collection(&collection.id)?;
            Ok((all.into_iter().map(|t| t.name).collect(), on.into_iter().map(|t| t.tag).collect()))
        });
        let (all_tags, on_collection): (Vec<String>, Vec<String>) = match read {
            Ok(tags) => tags,
            Err(e) => {
                tracing::warn!(target: "codemark::db", error = %e, "reading tags failed");
                self.notify(false, format!("Can't read tags: {e}"));
                return Some(true);
            }
        };
        tracing::debug!(
            target: "codemark::ui",
            collection = %collection.name,
            tags = all_tags.len(),
            on_collection = on_collection.len(),
            "tag picker opened"
        );
        self.tag_picker = Some(TagPicker::new(
            collection.id,
            collection.name,
            db.path().to_path_buf(),
            all_tags,
            on_collection,
        ));
        Some(true)
    }

    /// Route a key to the open tag picker. Always returns `true` (modal).
    pub(super) fn handle_tag_picker_key(&mut self, key: &KeyEvent) -> bool {
        let Some(picker) = self.tag_picker.as_mut() else { return false };
        match picker.handle_key(key) {
            TagPickerOutcome::Continue => {}
            TagPickerOutcome::Cancel => {
                tracing::debug!(target: "codemark::ui", "tag picker cancelled");
                self.tag_picker = None;
            }
            TagPickerOutcome::Save => {
                if let Some(picker) = self.tag_picker.take() {
                    self.save_collection_tags(&picker);
                }
            }
        }
        true
    }

    /// Apply the picker's difference to the collection's own database.
    fn save_collection_tags(&mut self, picker: &TagPicker) {
        let (added, removed) = picker.changes();
        if added.is_empty() && removed.is_empty() {
            tracing::debug!(target: "codemark::ui", "tag picker closed without changes");
            return;
        }
        let (create, apply): (Vec<String>, Vec<String>) =
            added.iter().cloned().partition(|t| picker.is_created(t));
        let write = |db: &Database| -> codemark_core::error::Result<Option<StaleEmbeddings>> {
            // One transaction: all of the edit is saved, or none of it.
            db.edit_collection_tags(
                &picker.collection_id,
                &create,
                &apply,
                &removed,
                Some("user"),
            )?;
            // Tags are part of the embedded text.
            Ok(StaleEmbeddings::for_collection(db, &picker.collection_id))
        };
        // Write through the pinned database, even if its repo has since left
        // the scope.
        let result = match self.workspace.dbs().find(|(_, db)| db.path() == picker.db_path) {
            Some((_, db)) => write(db),
            None => Database::open(&picker.db_path).and_then(|db| write(&db)),
        };
        match result {
            Ok(stale) => {
                StaleEmbeddings::refresh_in_background(
                    stale.into_iter().collect(),
                    &self.event_handler,
                );
                tracing::debug!(
                    target: "codemark::ui",
                    collection = %picker.collection_name,
                    added = added.len(),
                    removed = removed.len(),
                    "collection tags saved"
                );
                // Keep an active search's results, reconciled against the edit.
                self.refresh_after_tag_edit();
                let mut parts = Vec::new();
                if !added.is_empty() {
                    parts.push(format!("added {}", hashtags(&added)));
                }
                if !removed.is_empty() {
                    parts.push(format!("removed {}", hashtags(&removed)));
                }
                self.notify(true, format!("\"{}\": {}", picker.collection_name, parts.join(", ")));
            }
            Err(e) => {
                tracing::warn!(target: "codemark::ui", error = %e, "saving collection tags failed");
                // Nothing was saved; show what's stored now.
                self.refresh_after_tag_edit();
                self.notify(false, format!("Can't tag \"{}\": {e}", picker.collection_name));
            }
        }
    }

    /// Bindings shown while the tag picker is open.
    pub(super) fn tag_picker_bindings() -> [(&'static str, &'static str); 5] {
        [
            ("type", "Filter / new tag"),
            ("↑/↓", "Select tag"),
            ("Space", "Toggle"),
            ("Enter", "Apply typed tag & save"),
            ("Esc", "Cancel"),
        ]
    }

    /// Render the tag picker (if open) centered over `area`.
    pub(super) fn render_tag_picker(&self, area: Rect, buf: &mut Buffer) {
        if let Some(picker) = &self.tag_picker {
            render_picker(picker, area, buf);
        }
    }
}

fn hashtags(tags: &[String]) -> String {
    tags.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join(" ")
}

fn render_picker(picker: &TagPicker, area: Rect, buf: &mut Buffer) {
    let palette = crate::theme::palette();
    let width = (area.width.saturating_mul(3) / 5).clamp(30.min(area.width), 60);
    let height = area.height.saturating_sub(2).clamp(5.min(area.height), 20);
    let popup = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    crate::selection::clear_popup(popup, buf);
    let block = Block::bordered()
        .border_type(crate::browser::tabs::popup_border_type())
        .title(format!(" Tags on \"{}\" ", picker.collection_name))
        .title_style(Style::default().bold())
        .border_style(Style::default().fg(palette.accent));
    let inner = block.inner(popup);
    block.render(popup, buf);
    if inner.height < 3 {
        return;
    }

    let input = Line::from(vec![
        Span::styled("> ", Style::default().fg(palette.accent).bold()),
        // Keep the end (where typing happens) and the cursor in view.
        Span::raw(super::tag_manager::visible_tail(
            picker.filter(),
            inner.width.saturating_sub(3) as usize,
        )),
        Span::styled("█", Style::default().fg(palette.accent)),
    ]);
    buf.set_line(inner.x, inner.y, &input, inner.width);
    let (added, removed) = picker.changes();
    let pending = if added.is_empty() && removed.is_empty() {
        String::new()
    } else {
        format!("+{} -{} · ", added.len(), removed.len())
    };
    let hint = format!("{pending}Space toggle · Enter apply & save · Esc cancel");
    buf.set_line(
        inner.x,
        inner.y + 1,
        &Line::from(Span::styled(hint, Style::default().fg(palette.dim))),
        inner.width,
    );

    let list_area = Rect { y: inner.y + 2, height: inner.height - 2, ..inner };
    let rows = picker.rows();
    if rows.is_empty() {
        let msg = if picker.filter().is_empty() {
            "  No tags yet: type a name"
        } else {
            "  Not a valid tag name"
        };
        buf.set_line(
            list_area.x,
            list_area.y,
            &Line::from(Span::styled(msg, Style::default().fg(palette.dim).italic())),
            list_area.width,
        );
        return;
    }
    let capacity = list_area.height as usize;
    let offset = (picker.selected + 1).saturating_sub(capacity);
    for (i, row) in rows.iter().enumerate().skip(offset).take(capacity) {
        let y = list_area.y + (i - offset) as u16;
        let is_selected = i == picker.selected;
        let mut spans = vec![Span::raw(if is_selected { "▸ " } else { "  " })];
        match row {
            TagRow::Tag(t) => {
                let mark = if picker.is_checked(t) { "[x] " } else { "[ ] " };
                spans.push(Span::raw(mark));
                spans.push(Span::styled(format!("#{t}"), Style::default().fg(palette.marker)));
            }
            TagRow::Create(name) => {
                spans.push(Span::styled(
                    format!("+ Create \"#{name}\""),
                    Style::default().fg(palette.accent).bold(),
                ));
            }
        }
        let line = Line::from(spans);
        let line = if is_selected {
            let bar = Rect { y, height: 1, ..list_area };
            buf.set_style(bar, Style::default().bg(palette.accent).fg(palette.inverse));
            line.style(Style::default().bg(palette.accent).fg(palette.inverse))
        } else {
            line
        };
        buf.set_line(list_area.x, y, &line, list_area.width);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    fn picker() -> TagPicker {
        TagPicker::new(
            "c".into(),
            "tour".into(),
            PathBuf::from("/tmp/db"),
            vec!["auth".into(), "perf".into(), "api-v2".into()],
            vec!["perf".into(), "__derived".into()],
        )
    }

    fn type_str(p: &mut TagPicker, s: &str) {
        for c in s.chars() {
            p.handle_key(&key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn opens_with_the_collections_tags_checked() {
        let p = picker();
        let rows = p.rows();
        assert_eq!(
            rows,
            ["__derived", "api-v2", "auth", "perf"].map(|t| TagRow::Tag(t.into())).to_vec(),
            "tags on the collection but not registered are offered too"
        );
        assert!(p.is_checked("perf") && !p.is_checked("auth"));
        assert_eq!(p.changes(), (vec![], vec![]));
    }

    #[test]
    fn typing_filters_and_offers_to_create_a_new_name() {
        let mut p = picker();
        type_str(&mut p, "a");
        // Substring matches first, then subsequence ("perf" has no 'a').
        assert_eq!(p.rows()[..2], [TagRow::Tag("api-v2".into()), TagRow::Tag("auth".into())]);
        assert_eq!(p.rows().last(), Some(&TagRow::Create("a".into())), "no exact match");
        type_str(&mut p, "uth");
        assert_eq!(p.rows(), vec![TagRow::Tag("auth".into())], "exact match, no create row");
        p.push_str(" X");
        assert_eq!(p.filter(), "authX", "whitespace is dropped");
        assert_eq!(p.rows(), vec![TagRow::Create("authx".into())]);
    }

    #[test]
    fn space_toggles_and_creating_checks_the_new_tag() {
        let mut p = picker();
        // "__derived" is first; uncheck "perf" (last) and check "auth".
        p.handle_key(&key(KeyCode::Up));
        p.handle_key(&key(KeyCode::Char(' ')));
        p.handle_key(&key(KeyCode::Up));
        p.handle_key(&key(KeyCode::Char(' ')));
        type_str(&mut p, "Wip");
        assert_eq!(p.selected_row(), Some(TagRow::Create("wip".into())));
        p.handle_key(&key(KeyCode::Char(' ')));
        assert_eq!(p.filter(), "", "the filter clears");
        assert_eq!(p.selected_row(), Some(TagRow::Tag("wip".into())));
        assert_eq!(
            p.changes(),
            (vec!["auth".to_string(), "wip".to_string()], vec!["perf".to_string()])
        );
        assert_eq!(p.handle_key(&key(KeyCode::Enter)), TagPickerOutcome::Save);
        assert_eq!(p.handle_key(&key(KeyCode::Esc)), TagPickerOutcome::Cancel);
    }

    #[test]
    fn a_long_filter_keeps_its_end_and_the_cursor_visible() {
        let mut p = picker();
        let name = format!("{}-end", "x".repeat(80));
        type_str(&mut p, &name);
        let area = Rect::new(0, 0, 100, 20);
        let mut buf = Buffer::empty(area);
        render_picker(&p, area, &mut buf);
        let line: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .find(|l| l.contains("> "))
            .unwrap();
        assert!(line.contains("-end█"), "{line}");
    }

    #[test]
    fn enter_after_typing_applies_the_highlighted_tag() {
        // A new name: Enter creates and checks it.
        let mut p = picker();
        type_str(&mut p, "wip");
        assert_eq!(p.handle_key(&key(KeyCode::Enter)), TagPickerOutcome::Save);
        assert_eq!(p.changes(), (vec!["wip".to_string()], vec![]));
        assert!(p.is_created("wip"));

        // An existing tag: Enter checks it.
        let mut p = picker();
        type_str(&mut p, "aut");
        p.handle_key(&key(KeyCode::Enter));
        assert_eq!(p.changes(), (vec!["auth".to_string()], vec![]));
        assert!(!p.is_created("auth"), "picked, not typed as new");

        // Enter never unchecks, even on a checked match.
        let mut p = picker();
        type_str(&mut p, "perf");
        p.handle_key(&key(KeyCode::Enter));
        assert_eq!(p.changes(), (vec![], vec![]));

        // But an uncheck made with Space stands.
        let mut p = picker();
        type_str(&mut p, "perf");
        p.handle_key(&key(KeyCode::Char(' ')));
        p.handle_key(&key(KeyCode::Enter));
        assert_eq!(p.changes(), (vec![], vec!["perf".to_string()]));
    }

    mod layout {
        use super::*;
        use crate::browser::FocusArea;
        use crate::event::{Event, EventHandler, EventHandlerConfig};
        use codemark_core::engine::bookmark::{Collection, CollectionTag, Visibility};
        use std::path::Path;

        fn repo(name: &str, parent: &Path) -> PathBuf {
            let root = parent.join(name);
            Database::create(&root.join(".codemark").join("codemark.db")).unwrap();
            root
        }

        fn open(root: &Path) -> Database {
            Database::open(&root.join(".codemark").join("codemark.db")).unwrap()
        }

        fn collection(id: &str) -> Collection {
            Collection {
                id: id.to_string(),
                name: id.to_string(),
                description: None,
                visibility: Visibility::Private,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                created_by: None,
                created_branch: None,
                published_at: None,
                published_commit_sha: None,
                repo_url: None,
                repo_id: None,
                status: None,
                health: None,
                health_computed_at: None,
                updated_at: None,
                imported_from_url: None,
                prompt: None,
            }
        }

        fn tag(db: &Database, collection_id: &str, tag: &str) {
            db.insert_collection_tag(&CollectionTag {
                collection_id: collection_id.into(),
                tag: tag.into(),
                added_at: "2026-01-01T00:00:00Z".into(),
                added_by: None,
            })
            .unwrap();
        }

        fn press(layout: &mut BrowserLayout, code: KeyCode) {
            layout.handle_event(&Event::Key(key(code)));
        }

        /// Repos `a` (focused) and `b` both checked, each with a collection.
        /// The Collections tab is focused with `b`'s collection selected.
        fn layout(dir: &Path) -> (BrowserLayout, PathBuf, PathBuf) {
            let (a, b) = (repo("a", dir), repo("b", dir));
            open(&a).insert_collection(&collection("in-a")).unwrap();
            let db_b = open(&b);
            db_b.insert_collection(&collection("in-b")).unwrap();
            tag(&db_b, "in-b", "keep");
            tag(&db_b, "in-b", "drop");
            let handler = EventHandler::new(EventHandlerConfig::default()).unwrap();
            let mut layout = BrowserLayout::new(open(&a), handler);
            layout.workspace.set_scope(&[a.clone(), b.clone()]).unwrap();
            layout.workspace.set_focus(a.clone());
            let pos = layout.tab_position(ContentTab::Collections);
            layout.left_pane.content_panel.tabs.set_selected(pos);
            layout.refresh_all_panels();
            layout.set_focus(FocusArea::ContentPanel);
            let panel = layout.left_pane.content_panel.get_list_panel_mut(pos).unwrap();
            assert!(panel.select_by_user_data("in-b"), "b's collection is listed");
            (layout, a, b)
        }

        fn tags_on(root: &Path, id: &str) -> Vec<String> {
            let mut tags: Vec<_> = open(root)
                .list_tags_for_collection(id)
                .unwrap()
                .into_iter()
                .map(|t| t.tag)
                .collect();
            tags.sort();
            tags
        }

        #[test]
        fn saving_writes_only_the_difference_to_the_collections_own_repo() {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let _rt = rt.enter();
            let dir = tempfile::tempdir().unwrap();
            let (mut layout, a, b) = layout(dir.path());

            layout.handle_event(&Event::Key(key(KeyCode::Char('t'))));
            assert!(layout.has_active_dialog(), "the picker is modal");
            assert_eq!(layout.tag_picker.as_ref().unwrap().db_path, open(&b).path());

            // Rows: drop, keep. Uncheck "drop" and create "new".
            press(&mut layout, KeyCode::Char(' '));
            for c in "new".chars() {
                press(&mut layout, KeyCode::Char(c));
            }
            press(&mut layout, KeyCode::Char(' '));
            press(&mut layout, KeyCode::Enter);
            assert!(!layout.has_active_dialog());

            assert_eq!(tags_on(&b, "in-b"), ["keep", "new"]);
            assert!(open(&b).tag_exists("drop").unwrap(), "removing a tag keeps it");
            assert!(open(&a).list_tags_with_usage().unwrap().is_empty(), "a is untouched");
            let n = layout.pending_notification.take().expect("notification");
            assert!(n.success);
            assert_eq!(n.message, "\"in-b\": added #new, removed #drop");
        }

        #[test]
        fn saving_keeps_an_active_search() {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let _rt = rt.enter();
            let dir = tempfile::tempdir().unwrap();
            let (mut layout, _a, _b) = layout(dir.path());
            let pos = layout.tab_position(ContentTab::Collections);
            layout.left_pane.search.set_query("in-b");
            layout.search_contexts[ContentTab::Collections.index()] =
                Some(("in-b".into(), crate::browser::SearchMode::Fts));
            let panel = layout.left_pane.content_panel.get_list_panel_mut(pos).unwrap();
            let row = panel
                .all_items()
                .iter()
                .find(|i| i.user_data.as_deref() == Some("in-b"))
                .cloned()
                .unwrap();
            panel.set_search_items(vec![row]);

            layout.handle_event(&Event::Key(key(KeyCode::Char('t'))));
            press(&mut layout, KeyCode::Char(' '));
            press(&mut layout, KeyCode::Enter);

            let panel = layout.left_pane.content_panel.get_list_panel_mut(pos).unwrap();
            assert!(panel.is_search_active(), "the search survives the save");
            let ids: Vec<_> =
                panel.all_items().iter().filter_map(|i| i.user_data.clone()).collect();
            assert_eq!(ids, ["in-b"]);
        }

        #[test]
        fn the_overview_follows_when_a_tag_filter_drops_the_collection() {
            use crate::browser::FiltersTab;
            let rt = tokio::runtime::Runtime::new().unwrap();
            let _rt = rt.enter();
            let dir = tempfile::tempdir().unwrap();
            let (mut layout, _a, _b) = layout(dir.path());
            // Filter on #drop, which only in-b has, and show its overview.
            let tags = layout
                .left_pane
                .filters_panel
                .get_list_panel_mut(FiltersTab::Tags.index())
                .unwrap();
            tags.activate_by_user_data("drop");
            layout.update_tours_collections_inner(true);
            layout.update_content_live_preview();
            assert_eq!(layout.right_pane.active_collection_id.as_deref(), Some("in-b"));

            // Remove #drop from in-b: the filtered list is now empty.
            layout.handle_event(&Event::Key(key(KeyCode::Char('t'))));
            press(&mut layout, KeyCode::Char(' '));
            press(&mut layout, KeyCode::Enter);
            assert_eq!(layout.right_pane.active_collection_id, None, "the overview is cleared");
        }

        #[test]
        fn esc_throws_the_changes_away() {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let _rt = rt.enter();
            let dir = tempfile::tempdir().unwrap();
            let (mut layout, _a, b) = layout(dir.path());
            layout.handle_event(&Event::Key(key(KeyCode::Char('t'))));
            press(&mut layout, KeyCode::Char(' '));
            press(&mut layout, KeyCode::Esc);
            assert!(!layout.has_active_dialog());
            assert_eq!(tags_on(&b, "in-b"), ["drop", "keep"]);
        }
    }
}
