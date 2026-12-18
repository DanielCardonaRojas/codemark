//! Creating, renaming and deleting tags from the Filters panel's Tags tab (#365).
//!
//! With the Tags tab focused:
//!
//! - `n` opens a [`TagInput`] to create a tag in the focused repo.
//! - `R` opens it pre-filled with the selected tag to rename it. Renaming onto
//!   an existing name merges the two.
//! - `d` asks to delete the selected tag, which also removes it from every
//!   collection and bookmark using it.
//!
//! With several repos checked, the Tags list merges same-named tags, so a
//! rename or delete applies to every checked repo that has the tag. A new tag
//! goes to the focused repo.

use std::path::{Path, PathBuf};

use codemark_core::engine::tag::validate_tag_name;
use codemark_core::error::Error;
use codemark_core::storage::db::Database;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Widget};

use super::{BrowserLayout, ConfirmDialog, DialogAction, FiltersTab, FocusArea};

/// What the [`TagInput`] is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagInputKind {
    Create,
    Rename { old: String },
}

/// What a key press in the [`TagInput`] asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagInputOutcome {
    Continue,
    Cancel,
    /// Save under this (normalized) name.
    Submit(String),
}

/// A modal one-line input for a tag name.
#[derive(Debug, Clone)]
pub struct TagInput {
    pub kind: TagInputKind,
    text: String,
    /// Tags registered in the checked repos, to say what saving will do.
    existing: Vec<String>,
}

impl TagInput {
    pub fn create(existing: Vec<String>) -> Self {
        Self { kind: TagInputKind::Create, text: String::new(), existing }
    }

    pub fn rename(old: String, existing: Vec<String>) -> Self {
        Self { text: old.clone(), kind: TagInputKind::Rename { old }, existing }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Append typed or pasted text.
    pub fn push_str(&mut self, s: &str) {
        self.text.extend(s.chars().filter(|c| !c.is_control()));
    }

    /// What saving would do (`Ok`), or why it can't (`Err`).
    pub fn hint(&self) -> Result<String, String> {
        let name = validate_tag_name(&self.text).map_err(|e| match e {
            Error::Input(msg) => msg,
            other => other.to_string(),
        })?;
        let exists = self.existing.contains(&name);
        match &self.kind {
            TagInputKind::Create if exists => Err(format!("#{name} already exists")),
            TagInputKind::Create => Ok(format!("Creates #{name}")),
            TagInputKind::Rename { old } if *old == name => Err("Type a new name".to_string()),
            TagInputKind::Rename { old } if exists => {
                Ok(format!("Merges #{old} into the existing #{name}"))
            }
            TagInputKind::Rename { old } => Ok(format!("Renames #{old} to #{name}")),
        }
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> TagInputOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return TagInputOutcome::Cancel,
            KeyCode::Enter => {
                if self.hint().is_ok()
                    && let Ok(name) = validate_tag_name(&self.text)
                {
                    return TagInputOutcome::Submit(name);
                }
            }
            KeyCode::Backspace => {
                self.text.pop();
            }
            KeyCode::Char('u') if ctrl => self.text.clear(),
            KeyCode::Char(c) if !ctrl => self.text.push(c),
            _ => {}
        }
        TagInputOutcome::Continue
    }
}

/// The last path component of a repo root, for messages.
fn repo_label(root: &Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.display().to_string())
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl BrowserLayout {
    /// Whether the Filters panel has focus with its Tags tab showing.
    pub(super) fn tags_tab_focused(&self) -> bool {
        self.focus == FocusArea::FiltersPanel
            && FiltersTab::from_index(self.left_pane.filters_panel.tabs.selected_index())
                == Some(FiltersTab::Tags)
    }

    /// The tag under the cursor on the Tags tab. Placeholder rows ("No tags
    /// found", errors) carry no tag.
    fn selected_tag(&self) -> Option<String> {
        self.left_pane.filters_panel.active_panel()?.selected()?.user_data.clone()
    }

    /// Every tag registered in the checked repos.
    fn known_tags(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .workspace
            .dbs()
            .filter_map(|(_, db)| db.list_tags_with_usage().ok())
            .flatten()
            .map(|t| t.name)
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// `n` on the Tags tab. The new tag goes to the focused repo, so only its
    /// tags count as "already exists"; a tag that lives only in another
    /// checked repo can still be created here.
    pub(super) fn open_tag_create(&mut self) -> bool {
        tracing::debug!(target: "codemark::ui", "tag input opened (create)");
        let existing = self
            .workspace
            .focus_db()
            .list_tags_with_usage()
            .map(|tags| tags.into_iter().map(|t| t.name).collect())
            .unwrap_or_default();
        self.tag_input = Some(TagInput::create(existing));
        true
    }

    /// `R` on the Tags tab. `false` when no tag is selected.
    pub(super) fn open_tag_rename(&mut self) -> bool {
        let Some(old) = self.selected_tag() else { return false };
        tracing::debug!(target: "codemark::ui", tag = %old, "tag input opened (rename)");
        self.tag_input = Some(TagInput::rename(old, self.known_tags()));
        true
    }

    /// `d` on the Tags tab: confirm, listing what uses the tag and where.
    /// `false` when no tag is selected.
    pub(super) fn confirm_delete_tag(&mut self) -> bool {
        let Some(name) = self.selected_tag() else { return false };
        self.open_delete_dialog(&name, None);
        true
    }

    /// Ask to delete `name`, or report why it can't be asked. `changed_from`
    /// is the usage an earlier confirmation showed, when this is asking again.
    fn open_delete_dialog(&mut self, name: &str, changed_from: Option<(usize, usize)>) {
        match self.delete_scope(name) {
            Err(unreadable) => {
                // Deleting from the readable repos only would leave the tag
                // behind in the others while reporting success.
                self.notify(
                    false,
                    format!("Can't delete #{name}: can't read tags in {}", unreadable.join(", ")),
                );
            }
            Ok(None) => {
                self.notify(false, format!("Tag #{name} no longer exists"));
                self.refresh_tags();
            }
            Ok(Some((roots, usage))) => {
                let (collections, bookmarks) = usage;
                let mut message = String::new();
                if changed_from.is_some() {
                    message.push_str("What uses this tag changed since you confirmed.\n");
                }
                message.push_str(&format!("Delete tag #{name}?"));
                if collections + bookmarks == 0 {
                    message.push_str("\nNothing uses it.");
                } else {
                    message.push_str(&format!(
                        "\nUsed by {}, {}.\nIt will be removed from all of them.",
                        plural(collections, "collection", "collections"),
                        plural(bookmarks, "bookmark", "bookmarks"),
                    ));
                }
                // Deleting reaches every listed repo, used or not.
                if self.workspace.is_multi() {
                    let repos: Vec<_> = roots.iter().map(|r| repo_label(r)).collect();
                    message.push_str(&format!("\nDeletes it in {}.", repos.join(", ")));
                }
                self.request_confirmation(ConfirmDialog::new(
                    "Delete Tag",
                    message,
                    DialogAction::DeleteTag { name: name.to_string(), repo_roots: roots, usage },
                ));
            }
        }
    }

    /// The checked repos that have `name` and its total (collections,
    /// bookmarks) usage there; `None` if no checked repo has it. `Err` names
    /// the repos whose tags can't be read, so "unreadable" isn't taken as
    /// "doesn't have it".
    #[allow(clippy::type_complexity)]
    fn delete_scope(
        &self,
        name: &str,
    ) -> Result<Option<(Vec<PathBuf>, (usize, usize))>, Vec<String>> {
        let (mut collections, mut bookmarks) = (0, 0);
        let mut roots = Vec::new();
        let mut unreadable = Vec::new();
        for (root, db) in self.workspace.dbs() {
            match db.list_tags_with_usage() {
                Ok(tags) => {
                    if let Some(t) = tags.into_iter().find(|t| t.name == name) {
                        collections += t.collections;
                        bookmarks += t.bookmarks;
                        roots.push(root.to_path_buf());
                    }
                }
                Err(e) => {
                    tracing::warn!(target: "codemark::db", repo = %root.display(), error = %e, "reading tags failed");
                    unreadable.push(repo_label(root));
                }
            }
        }
        if !unreadable.is_empty() {
            return Err(unreadable);
        }
        Ok((!roots.is_empty()).then_some((roots, (collections, bookmarks))))
    }

    /// Run a confirmed delete, unless what it would remove changed while the
    /// dialog was open (another process can write meanwhile): then ask again
    /// with the current usage.
    pub(super) fn delete_confirmed_tag(
        &mut self,
        name: &str,
        repo_roots: &[PathBuf],
        confirmed: (usize, usize),
    ) {
        match self.delete_scope(name) {
            Ok(Some((roots, usage))) if roots == repo_roots && usage == confirmed => {
                self.delete_tag_everywhere(name, repo_roots);
            }
            Ok(Some(_)) => {
                tracing::debug!(target: "codemark::ui", tag = %name, "tag usage changed; asking again");
                self.open_delete_dialog(name, Some(confirmed));
            }
            _ => self.open_delete_dialog(name, None),
        }
    }

    /// Rebuild the panels after a tag edit, keeping an active search's
    /// results (reconciled against the edit) instead of the full lists.
    pub(super) fn refresh_after_tag_edit(&mut self) {
        // A preview resolved before the edit would land afterwards showing the
        // old tags; drop it, and load the selection again if it was loading.
        let was_loading = self.inflight_preview.is_some() || self.pending_preview.is_some();
        let before = self.selected_content_row();
        self.cancel_inflight_preview();
        self.refresh_all_panels_preserving_search();
        self.reconcile_preserved_search_rows();
        // A checked tag filter can drop the selected row; the list then
        // selects another (at the same index), or none. Follow it.
        let after = self.selected_content_row();
        if self.focus == FocusArea::ContentPanel && before.is_some() && after.is_none() {
            self.right_pane.clear_preview_state(self.workspace.focus_db());
        } else if was_loading || after != before {
            self.update_content_live_preview();
        }
    }

    /// The (id, repo) of the selected row in the active content tab.
    fn selected_content_row(&self) -> Option<(Option<String>, Option<String>)> {
        let row = self.left_pane.content_panel.active_panel()?.selected()?;
        Some((row.user_data.clone(), row.repo_root().map(str::to_string)))
    }

    /// Route a key to the open tag input. Always returns `true` (modal).
    pub(super) fn handle_tag_input_key(&mut self, key: &KeyEvent) -> bool {
        let Some(input) = self.tag_input.as_mut() else { return false };
        match input.handle_key(key) {
            TagInputOutcome::Continue => {}
            TagInputOutcome::Cancel => {
                tracing::debug!(target: "codemark::ui", "tag input cancelled");
                self.tag_input = None;
            }
            TagInputOutcome::Submit(name) => {
                if let Some(input) = self.tag_input.take() {
                    match input.kind {
                        TagInputKind::Create => self.create_tag(&name),
                        TagInputKind::Rename { old } => self.rename_tag_everywhere(&old, &name),
                    }
                }
            }
        }
        true
    }

    /// Create a tag in the focused repo.
    fn create_tag(&mut self, name: &str) {
        match self.workspace.focus_db().create_tag(name, Some("user")) {
            Ok((name, _)) => {
                tracing::debug!(target: "codemark::ui", tag = %name, "tag created");
                self.refresh_tags();
                if let Some(panel) =
                    self.left_pane.filters_panel.get_list_panel_mut(FiltersTab::Tags.index())
                {
                    panel.select_by_user_data(&name);
                }
                self.notify(true, format!("Created tag #{name}"));
            }
            Err(e) => {
                tracing::warn!(target: "codemark::ui", error = %e, "creating tag failed");
                self.notify(false, format!("Can't create tag: {e}"));
            }
        }
    }

    /// Rename a tag in every checked repo that has it. A checked filter on the
    /// old name moves to the new one.
    fn rename_tag_everywhere(&mut self, old: &str, new: &str) {
        let was_checked = self
            .left_pane
            .filters_panel
            .get_list_panel_mut(FiltersTab::Tags.index())
            .is_some_and(|p| p.active_items().iter().any(|t| t == old));
        let mut renamed = 0;
        let mut errors = Vec::new();
        let mut stale = Vec::new();
        for (root, db) in self.workspace.dbs() {
            match db.tag_exists(old) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(e) => {
                    errors.push(format!("{}: {e}", repo_label(root)));
                    continue;
                }
            }
            let indexed = StaleEmbeddings::find(db, old);
            match db.rename_tag(old, new) {
                Ok(_) => {
                    renamed += 1;
                    stale.extend(indexed);
                }
                Err(e) => errors.push(format!("{}: {e}", repo_label(root))),
            }
        }
        tracing::debug!(target: "codemark::ui", %old, %new, renamed, failed = errors.len(), "tag renamed");
        StaleEmbeddings::refresh_in_background(stale, &self.event_handler);

        self.refresh_after_tag_edit();
        // Move the checkmark only if some repo actually renamed the tag; if
        // every write failed, the old name is still the one to filter on.
        let moved = was_checked && renamed > 0;
        if renamed > 0
            && let Some(panel) =
                self.left_pane.filters_panel.get_list_panel_mut(FiltersTab::Tags.index())
        {
            if moved {
                panel.activate_by_user_data(new);
            }
            panel.select_by_user_data(new);
        }
        if moved {
            self.update_tours_collections_inner(true);
        }

        if !errors.is_empty() {
            self.notify(false, format!("Can't rename #{old}: {}", errors.join("; ")));
        } else if renamed == 0 {
            self.notify(false, format!("Tag #{old} no longer exists"));
        } else {
            self.notify(true, format!("Renamed #{old} to #{new}"));
        }
    }

    /// Delete a tag from the given repos (pinned when the dialog opened).
    /// Repos that have left the scope since are opened directly.
    fn delete_tag_everywhere(&mut self, name: &str, repo_roots: &[PathBuf]) {
        let mut errors = Vec::new();
        let mut stale = Vec::new();
        for root in repo_roots {
            let delete = |db: &Database| {
                let indexed = StaleEmbeddings::find(db, name);
                db.delete_tag(name).map(|_| indexed)
            };
            let result = match self.workspace.get(root) {
                Some(db) => delete(db),
                None => Database::open(&root.join(".codemark").join("codemark.db"))
                    .and_then(|db| delete(&db)),
            };
            match result {
                Ok(indexed) => stale.extend(indexed),
                Err(e) => errors.push(format!("{}: {e}", repo_label(root))),
            }
        }
        tracing::debug!(target: "codemark::ui", tag = %name, repos = repo_roots.len(), failed = errors.len(), "tag deleted");
        StaleEmbeddings::refresh_in_background(stale, &self.event_handler);
        // A checked filter on the tag disappears with its row in the refresh.
        self.refresh_after_tag_edit();
        if errors.is_empty() {
            self.notify(true, format!("Deleted tag #{name}"));
        } else {
            self.notify(false, format!("Can't delete #{name}: {}", errors.join("; ")));
        }
    }

    /// Bindings shown while the tag input is open.
    pub(super) fn tag_input_bindings() -> [(&'static str, &'static str); 3] {
        [("type", "Tag name"), ("Enter", "Save"), ("Esc", "Cancel")]
    }

    /// Render the tag input (if open) centered over `area`.
    pub(super) fn render_tag_input(&self, area: Rect, buf: &mut Buffer) {
        if let Some(input) = &self.tag_input {
            render_input(input, area, buf);
        }
    }
}

/// The end of `text` that fits in `width` columns, so the cursor and the
/// latest typing stay visible once a long name fills the input.
pub(super) fn visible_tail(text: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    let mut used = 0;
    let mut start = text.len();
    for (i, c) in text.char_indices().rev() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            break;
        }
        used += w;
        start = i;
    }
    text[start..].to_string()
}

/// Collections and bookmarks in one repo that use a tag and already have a
/// search embedding. Tags are part of the embedded text, so a rename or
/// delete leaves those vectors stale. Rows that were never embedded are
/// skipped: there is nothing stale, and refreshing them would load the model
/// for nothing.
#[cfg_attr(not(feature = "semantic"), allow(dead_code))]
pub(super) struct StaleEmbeddings {
    db_path: PathBuf,
    collections: Vec<String>,
    bookmarks: Vec<String>,
}

impl StaleEmbeddings {
    /// Collected before the write, while the rows still carry the tag.
    #[cfg(feature = "semantic")]
    fn find(db: &Database, tag: &str) -> Option<Self> {
        codemark_core::embeddings::VecStore::ensure_extension_loaded();
        // A missing embeddings table reads as "nothing embedded".
        let embedded = |table: &str, column: &str, ids: Vec<String>| -> Vec<String> {
            let sql = format!("SELECT 1 FROM {table} WHERE {column} = ?1");
            ids.into_iter()
                .filter(|id| db.conn().query_row(&sql, [id], |_| Ok(())).is_ok())
                .collect()
        };
        let collections = embedded(
            "collection_embeddings",
            "collection_id",
            db.collection_ids_with_tag(tag).ok()?,
        );
        let bookmarks =
            embedded("bookmark_embeddings", "bookmark_id", db.bookmark_ids_with_tag(tag).ok()?);
        (!collections.is_empty() || !bookmarks.is_empty()).then(|| Self {
            db_path: db.path().to_path_buf(),
            collections,
            bookmarks,
        })
    }

    #[cfg(not(feature = "semantic"))]
    fn find(_db: &Database, _tag: &str) -> Option<Self> {
        None
    }

    /// One collection whose tags changed, if it has an embedding.
    #[cfg(feature = "semantic")]
    pub(super) fn for_collection(db: &Database, id: &str) -> Option<Self> {
        codemark_core::embeddings::VecStore::ensure_extension_loaded();
        db.conn()
            .query_row("SELECT 1 FROM collection_embeddings WHERE collection_id = ?1", [id], |_| {
                Ok(())
            })
            .ok()?;
        Some(Self {
            db_path: db.path().to_path_buf(),
            collections: vec![id.to_string()],
            bookmarks: Vec::new(),
        })
    }

    #[cfg(not(feature = "semantic"))]
    pub(super) fn for_collection(_db: &Database, _id: &str) -> Option<Self> {
        None
    }

    /// Re-embed off the UI thread (it loads the model). Each repo's own
    /// config decides whether semantic search is on and which model to use.
    /// Refreshes run one at a time (see the lock below). When done, sends
    /// [`Event::EmbeddingsRefreshed`] so an active search re-runs against the
    /// new vectors; the search right after the edit may have read the old ones.
    ///
    /// [`Event::EmbeddingsRefreshed`]: crate::event::Event::EmbeddingsRefreshed
    #[cfg(feature = "semantic")]
    pub(super) fn refresh_in_background(jobs: Vec<Self>, events: &crate::event::EventHandler) {
        if jobs.is_empty() {
            return;
        }
        let events = events.clone();
        tokio::task::spawn_blocking(move || {
            // One refresh at a time. Each reads the rows when it runs, not when
            // it was queued, so whichever finishes last saved the latest tags
            // and an older edit's refresh can't overwrite a newer one.
            static REFRESH: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _turn = REFRESH.lock().unwrap_or_else(|e| e.into_inner());
            let handle = tokio::runtime::Handle::current();
            let mut failed = Vec::new();
            for job in jobs {
                if let Err(e) = job.refresh(&handle) {
                    tracing::warn!(
                        target: "codemark::embeddings",
                        db = %job.db_path.display(),
                        error = %e,
                        "refreshing embeddings after a tag edit failed"
                    );
                    // `<repo>/.codemark/codemark.db` → the repo's name.
                    let repo = job.db_path.parent().and_then(|d| d.parent());
                    failed.push(
                        repo.map(repo_label).unwrap_or_else(|| job.db_path.display().to_string()),
                    );
                }
            }
            let _ = events.send(crate::event::Event::EmbeddingsRefreshed { failed });
        });
    }

    #[cfg(not(feature = "semantic"))]
    pub(super) fn refresh_in_background(_jobs: Vec<Self>, _events: &crate::event::EventHandler) {}

    #[cfg(feature = "semantic")]
    fn refresh(&self, handle: &tokio::runtime::Handle) -> codemark_core::error::Result<()> {
        use codemark_core::embeddings::EmbeddingModel;
        let Some(codemark_dir) = self.db_path.parent() else { return Ok(()) };
        let config = codemark_core::config::Config::load_layered(codemark_dir);
        if !config.semantic.is_enabled() {
            return Ok(());
        }
        let model = config
            .semantic
            .model
            .as_deref()
            .and_then(|m| m.parse::<EmbeddingModel>().ok())
            .unwrap_or(EmbeddingModel::AllMiniLmL6V2);
        let repo = codemark_core::storage::SemanticRepo::with_config(
            config.semantic.get_models_dir(),
            model,
            config.semantic.get_distance_metric(),
            config.semantic.effective_threshold(),
        );
        let mut db = Database::open(&self.db_path)?;
        let collections: Vec<_> = self
            .collections
            .iter()
            .filter_map(|id| db.get_collection_by_id(id).ok().flatten())
            .collect();
        let bookmarks: Vec<_> =
            self.bookmarks.iter().filter_map(|id| db.get_bookmark(id).ok().flatten()).collect();
        // Each kind is refreshed even if the other fails.
        let collections_result =
            handle.block_on(repo.store_collection_embeddings(db.conn_mut(), &collections));
        let bookmarks_result = handle.block_on(repo.store_embeddings(db.conn_mut(), &bookmarks));
        collections_result?;
        bookmarks_result?;
        tracing::debug!(
            target: "codemark::embeddings",
            collections = collections.len(),
            bookmarks = bookmarks.len(),
            "refreshed embeddings after a tag edit"
        );
        Ok(())
    }
}

fn render_input(input: &TagInput, area: Rect, buf: &mut Buffer) {
    let palette = crate::theme::palette();
    let width = (area.width.saturating_mul(3) / 5).clamp(30.min(area.width), 60);
    let height = 4.min(area.height);
    let popup = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    crate::selection::clear_popup(popup, buf);
    let title = match &input.kind {
        TagInputKind::Create => " New tag ".to_string(),
        TagInputKind::Rename { old } => format!(" Rename #{old} "),
    };
    let block = Block::bordered()
        .border_type(crate::browser::tabs::popup_border_type())
        .title(title)
        .title_style(Style::default().bold())
        .border_style(Style::default().fg(palette.accent));
    let inner = block.inner(popup);
    block.render(popup, buf);
    if inner.height == 0 {
        return;
    }
    let line = Line::from(vec![
        Span::styled("#", Style::default().fg(palette.accent).bold()),
        Span::raw(visible_tail(input.text(), inner.width.saturating_sub(2) as usize)),
        Span::styled("█", Style::default().fg(palette.accent)),
    ]);
    buf.set_line(inner.x, inner.y, &line, inner.width);
    if inner.height < 2 {
        return;
    }
    let hint = match input.hint() {
        Ok(msg) => Span::styled(msg, Style::default().fg(palette.dim)),
        Err(msg) => Span::styled(msg, Style::default().fg(palette.error)),
    };
    buf.set_line(inner.x, inner.y + 1, &Line::from(hint), inner.width);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Event, EventHandler, EventHandlerConfig};
    use codemark_core::engine::bookmark::{Collection, CollectionTag, Visibility};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    fn type_str(layout: &mut BrowserLayout, s: &str) {
        for c in s.chars() {
            layout.handle_event(&Event::Key(key(KeyCode::Char(c))));
        }
    }

    #[test]
    fn the_input_validates_and_explains_what_saving_does() {
        let existing = vec!["auth".to_string(), "perf".to_string()];
        let mut create = TagInput::create(existing.clone());
        assert!(create.hint().is_err(), "empty");
        create.push_str("Auth");
        assert_eq!(create.hint(), Err("#auth already exists".into()));
        assert_eq!(create.handle_key(&key(KeyCode::Enter)), TagInputOutcome::Continue);
        create.handle_key(&key(KeyCode::Char('n')));
        assert_eq!(create.hint(), Ok("Creates #authn".into()));
        create.push_str(" x");
        assert!(create.hint().unwrap_err().contains("whitespace"));

        let mut rename = TagInput::rename("auth".into(), existing);
        assert_eq!(rename.text(), "auth", "pre-filled");
        assert_eq!(rename.hint(), Err("Type a new name".into()));
        rename.handle_key(&KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        rename.push_str("PERF");
        assert_eq!(rename.hint(), Ok("Merges #auth into the existing #perf".into()));
        assert_eq!(rename.handle_key(&key(KeyCode::Enter)), TagInputOutcome::Submit("perf".into()));
        assert_eq!(rename.handle_key(&key(KeyCode::Esc)), TagInputOutcome::Cancel);
    }

    /// A git-less repo root with an initialized database.
    fn repo(name: &str, parent: &Path) -> PathBuf {
        let root = parent.join(name);
        std::fs::create_dir_all(root.join(".codemark")).unwrap();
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

    fn tag_collection(db: &Database, id: &str, tag: &str) {
        db.insert_collection(&collection(id)).unwrap();
        db.insert_collection_tag(&CollectionTag {
            collection_id: id.into(),
            tag: tag.into(),
            added_at: "2026-01-01T00:00:00Z".into(),
            added_by: None,
        })
        .unwrap();
    }

    /// A layout over repo `a` (focused), optionally with `b` checked too, with
    /// the Tags tab focused.
    fn layout(dir: &Path, with_b: bool) -> (BrowserLayout, PathBuf, PathBuf) {
        let (a, b) = (repo("a", dir), repo("b", dir));
        let handler = EventHandler::new(EventHandlerConfig::default()).unwrap();
        let mut layout = BrowserLayout::new(open(&a), handler);
        if with_b {
            layout.workspace.set_scope(&[a.clone(), b.clone()]).unwrap();
            layout.workspace.set_focus(a.clone());
        }
        layout.refresh_all_panels();
        layout.set_focus(FocusArea::FiltersPanel);
        layout.left_pane.filters_panel.tabs.set_selected(FiltersTab::Tags.index());
        (layout, a, b)
    }

    fn select_tag(layout: &mut BrowserLayout, name: &str) {
        layout.refresh_tags();
        let panel = layout.left_pane.filters_panel.get_list_panel_mut(0).unwrap();
        assert!(panel.select_by_user_data(name), "#{name} is listed");
    }

    fn tag_rows(layout: &mut BrowserLayout) -> Vec<(String, Option<String>)> {
        layout.refresh_tags();
        layout
            .left_pane
            .filters_panel
            .get_list_panel_mut(0)
            .unwrap()
            .all_items()
            .iter()
            .filter_map(|i| i.user_data.clone().map(|u| (u, i.get_metadata().map(str::to_string))))
            .collect()
    }

    #[test]
    fn n_creates_a_tag_that_nothing_uses_yet() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, a, _) = layout(dir.path(), false);
        layout.handle_event(&Event::Key(key(KeyCode::Char('n'))));
        assert!(layout.has_active_dialog(), "the input is modal");
        type_str(&mut layout, "Needs-Review");
        layout.handle_event(&Event::Key(key(KeyCode::Enter)));
        assert!(!layout.has_active_dialog());
        assert!(open(&a).tag_exists("needs-review").unwrap());
        assert_eq!(tag_rows(&mut layout), vec![("needs-review".into(), Some("0".into()))]);
    }

    #[test]
    fn a_long_name_scrolls_so_its_end_stays_visible() {
        assert_eq!(visible_tail("short", 10), "short");
        assert_eq!(visible_tail("a-very-long-tag", 6), "ng-tag");
        assert_eq!(visible_tail("abcdef", 3), "def");
        assert_eq!(visible_tail("ab日本", 3), "本", "a wide char that doesn't fit is left out");
    }

    #[test]
    fn create_only_refuses_names_the_focused_repo_has() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, a, b) = layout(dir.path(), true);
        open(&b).create_tag("only-in-b", None).unwrap();
        layout.handle_event(&Event::Key(key(KeyCode::Char('n'))));
        type_str(&mut layout, "only-in-b");
        layout.handle_event(&Event::Key(key(KeyCode::Enter)));
        assert!(open(&a).tag_exists("only-in-b").unwrap(), "created in the focused repo");
    }

    #[test]
    fn esc_closes_the_input_without_creating() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, a, _) = layout(dir.path(), false);
        layout.handle_event(&Event::Key(key(KeyCode::Char('n'))));
        type_str(&mut layout, "wip");
        layout.handle_event(&Event::Key(key(KeyCode::Esc)));
        assert!(!layout.has_active_dialog());
        assert!(open(&a).list_tags_with_usage().unwrap().is_empty());
    }

    #[test]
    fn rename_merges_in_every_checked_repo_and_moves_the_filter() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, a, b) = layout(dir.path(), true);
        tag_collection(&open(&a), "ca", "authn");
        tag_collection(&open(&b), "cb", "authn");
        tag_collection(&open(&b), "cb2", "auth");
        select_tag(&mut layout, "authn");
        layout
            .left_pane
            .filters_panel
            .get_list_panel_mut(0)
            .unwrap()
            .activate_by_user_data("authn");

        layout.handle_event(&Event::Key(key(KeyCode::Char('R'))));
        layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)));
        type_str(&mut layout, "auth");
        layout.handle_event(&Event::Key(key(KeyCode::Enter)));

        for root in [&a, &b] {
            assert!(!open(root).tag_exists("authn").unwrap());
            assert!(open(root).tag_exists("auth").unwrap());
        }
        let checked = layout.left_pane.filters_panel.get_list_panel_mut(0).unwrap().active_items();
        assert_eq!(checked, vec!["auth".to_string()], "the checkmark follows the new name");
        assert_eq!(tag_rows(&mut layout), vec![("auth".into(), Some("3".into()))]);
    }

    #[test]
    fn delete_asks_first_and_names_the_repos() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, a, b) = layout(dir.path(), true);
        tag_collection(&open(&a), "ca", "wip");
        open(&b).create_tag("wip", None).unwrap();
        select_tag(&mut layout, "wip");
        layout.left_pane.filters_panel.get_list_panel_mut(0).unwrap().activate_by_user_data("wip");

        layout.handle_event(&Event::Key(key(KeyCode::Char('d'))));
        let dialog = layout.dialog.as_ref().expect("confirmation");
        assert_eq!(dialog.title, "Delete Tag");
        assert!(
            dialog.message.contains("Used by 1 collection, 0 bookmarks.")
                && dialog.message.contains("Deletes it in a, b."),
            "{}",
            dialog.message
        );

        // Cancel keeps it.
        layout.handle_event(&Event::Key(key(KeyCode::Esc)));
        assert!(open(&a).tag_exists("wip").unwrap());

        // Confirm deletes it everywhere and drops the checked filter.
        layout.handle_event(&Event::Key(key(KeyCode::Char('d'))));
        layout.handle_event(&Event::Key(key(KeyCode::Tab)));
        layout.handle_event(&Event::Key(key(KeyCode::Enter)));
        for root in [&a, &b] {
            assert!(!open(root).tag_exists("wip").unwrap());
        }
        assert!(open(&a).list_collection_tags().unwrap().is_empty());
        let checked = layout.left_pane.filters_panel.get_list_panel_mut(0).unwrap().active_items();
        assert!(checked.is_empty(), "the checkmark goes with the tag");
    }

    #[test]
    fn the_tours_tab_counts_only_tours() {
        use super::super::{ContentTab, TabbedPanel};
        let dir = tempfile::tempdir().unwrap();
        let db = open(&repo("a", dir.path()));
        tag_collection(&db, "draft", "auth");
        let mut tour = collection("tour");
        tour.published_at = Some("2026-01-02T00:00:00Z".into());
        db.insert_collection(&tour).unwrap();
        db.apply_collection_tag("tour", "auth", None).unwrap();
        db.apply_collection_tag("draft", "wip", None).unwrap();

        let count = |tab| -> Vec<(String, String)> {
            let (tags, _) = TabbedPanel::build_tags_branches_items(std::iter::once(&db), tab);
            tags.iter()
                .map(|i| {
                    (i.user_data.clone().unwrap(), i.get_metadata().unwrap_or_default().to_string())
                })
                .collect()
        };
        assert_eq!(
            count(ContentTab::Collections),
            [("auth".into(), "2".into()), ("wip".into(), "1".into())]
        );
        assert_eq!(
            count(ContentTab::Tours),
            [("auth".into(), "1".into()), ("wip".into(), "0".into())]
        );
    }

    #[test]
    fn delete_asks_again_if_usage_changed_while_the_dialog_was_open() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, a, _) = layout(dir.path(), false);
        tag_collection(&open(&a), "ca", "wip");
        select_tag(&mut layout, "wip");
        layout.handle_event(&Event::Key(key(KeyCode::Char('d'))));

        // Another process tags a second collection before the user confirms.
        tag_collection(&open(&a), "cb", "wip");
        layout.handle_event(&Event::Key(key(KeyCode::Tab)));
        layout.handle_event(&Event::Key(key(KeyCode::Enter)));
        assert!(open(&a).tag_exists("wip").unwrap(), "nothing deleted yet");
        let dialog = layout.dialog.as_ref().expect("asked again");
        assert!(dialog.message.contains("changed since you confirmed"), "{}", dialog.message);
        assert!(dialog.message.contains("Used by 2 collections"), "{}", dialog.message);

        layout.handle_event(&Event::Key(key(KeyCode::Tab)));
        layout.handle_event(&Event::Key(key(KeyCode::Enter)));
        assert!(!open(&a).tag_exists("wip").unwrap());
    }

    #[test]
    fn a_rename_that_changes_nothing_does_not_check_the_target() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, a, _) = layout(dir.path(), false);
        tag_collection(&open(&a), "ca", "authn");
        tag_collection(&open(&a), "cb", "auth");
        select_tag(&mut layout, "authn");
        layout
            .left_pane
            .filters_panel
            .get_list_panel_mut(0)
            .unwrap()
            .activate_by_user_data("authn");

        layout.handle_event(&Event::Key(key(KeyCode::Char('R'))));
        layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)));
        type_str(&mut layout, "auth");
        // Another process deletes `authn` first, so the rename writes nothing.
        open(&a).delete_tag("authn").unwrap();
        layout.handle_event(&Event::Key(key(KeyCode::Enter)));

        let checked = layout.left_pane.filters_panel.get_list_panel_mut(0).unwrap().active_items();
        assert!(!checked.contains(&"auth".to_string()), "the target isn't checked: {checked:?}");
        let n = layout.pending_notification.take().expect("notification");
        assert!(!n.success);
    }

    #[test]
    fn deleting_an_unused_tag_still_names_the_repos() {
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, a, b) = layout(dir.path(), true);
        open(&a).create_tag("idle", None).unwrap();
        open(&b).create_tag("idle", None).unwrap();
        select_tag(&mut layout, "idle");

        layout.handle_event(&Event::Key(key(KeyCode::Char('d'))));
        let message = &layout.dialog.as_ref().expect("confirmation").message;
        assert!(message.contains("Nothing uses it."), "{message}");
        assert!(message.contains("Deletes it in a, b."), "{message}");
    }

    #[test]
    fn a_tag_edit_drops_a_preview_resolved_before_it() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, _, _) = layout(dir.path(), false);
        layout.inflight_preview = Some((None, 0));
        let before = layout.active_preview_request;

        layout.refresh_after_tag_edit();
        assert_ne!(layout.active_preview_request, before, "the old result is stale");
        assert!(layout.inflight_preview.is_none());
    }

    #[test]
    fn esc_in_search_drops_reconcile_re_runs_too() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, _, _) = layout(dir.path(), false);
        layout.reconcile_search_requests.insert(super::super::RECONCILE_REQUEST_BASE | 1, 0);
        layout.search_contexts[0] = Some(("q".into(), super::super::SearchMode::Semantic));
        layout.pending_user_search =
            Some((layout.active_search_request, super::super::ContentTab::Bookmarks));
        layout.set_focus(FocusArea::Search);

        layout.handle_event(&Event::Key(key(KeyCode::Esc)));
        assert!(layout.reconcile_search_requests.is_empty());
        assert_eq!(layout.search_contexts, [None, None]);
        assert!(layout.pending_user_search.is_none());
    }

    #[test]
    fn a_search_result_settles_the_pending_search() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, _, _) = layout(dir.path(), false);
        let id = layout.active_search_request;
        layout.pending_user_search = Some((id, super::super::ContentTab::Bookmarks));
        layout.handle_event(&Event::SearchError { request_id: id, msg: "x".into() });
        assert!(layout.pending_user_search.is_none());
    }

    #[test]
    fn finished_embedding_refreshes_are_handled() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, _, _) = layout(dir.path(), false);
        // With no active search there's nothing to re-run.
        assert!(layout.handle_event(&Event::EmbeddingsRefreshed { failed: vec![] }));
        assert!(layout.pending_notification.is_none());
        // A failed refresh is reported, not passed off as a rebuilt index.
        layout.handle_event(&Event::EmbeddingsRefreshed { failed: vec!["b".into()] });
        let n = layout.pending_notification.take().expect("notification");
        assert!(!n.success);
        assert!(n.message.contains("b"), "{}", n.message);
    }

    #[test]
    fn tag_keys_need_a_tag_under_the_cursor() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, _, _) = layout(dir.path(), false);
        // Only the "No tags found" row.
        layout.handle_event(&Event::Key(key(KeyCode::Char('R'))));
        layout.handle_event(&Event::Key(key(KeyCode::Char('d'))));
        assert!(!layout.has_active_dialog());
    }

    #[test]
    fn counts_follow_the_content_tab_and_unused_tags_are_listed() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let (mut layout, a, _) = layout(dir.path(), false);
        tag_collection(&open(&a), "ca", "auth");
        open(&a).create_tag("idle", None).unwrap();
        let collections = layout.tab_position(super::super::ContentTab::Collections);
        layout.left_pane.content_panel.tabs.set_selected(collections);
        assert_eq!(
            tag_rows(&mut layout),
            vec![("auth".into(), Some("1".into())), ("idle".into(), Some("0".into()))]
        );
    }
}
