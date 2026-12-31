//! `g` on a bookmark: go to the collection it belongs to.
//!
//! A bookmark in one collection opens that collection on the bookmark's step
//! straight away. One in several collections first shows a small modal list to
//! choose from; one in none (an orphan) says so in a notification.

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Widget};

use codemark_core::engine::bookmark::Collection;

use super::right_pane::StepTarget;
use super::tabs::ContentTab;
use super::{BrowserLayout, FocusArea};

/// The modal list shown when a bookmark belongs to several collections.
#[derive(Debug, Clone)]
pub struct CollectionPicker {
    /// Full id of the bookmark whose collections are listed.
    pub bookmark_id: String,
    /// The repo the bookmark (and so its collections) lives in.
    pub repo_root: Option<String>,
    /// The bookmark's collections, by name.
    pub collections: Vec<Collection>,
    selected: usize,
}

/// What a key did to the picker.
#[derive(Debug, PartialEq, Eq)]
enum PickerOutcome {
    Continue,
    Cancel,
    Pick(usize),
}

impl CollectionPicker {
    fn new(bookmark_id: String, repo_root: Option<String>, collections: Vec<Collection>) -> Self {
        Self { bookmark_id, repo_root, collections, selected: 0 }
    }

    fn handle_key(&mut self, key: &KeyEvent) -> PickerOutcome {
        let last = self.collections.len().saturating_sub(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return PickerOutcome::Cancel,
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::Enter => return PickerOutcome::Pick(self.selected),
            _ => {}
        }
        PickerOutcome::Continue
    }
}

impl BrowserLayout {
    /// The bookmark `g` acts on, with the repo it lives in: the selected row
    /// on the Bookmarks list, or a single bookmark open in the preview. `None`
    /// anywhere else (a collection's own steps already show their collection).
    fn collection_jump_source(&self) -> Option<(String, Option<String>)> {
        match self.focus {
            FocusArea::ContentPanel if self.active_content_tab() == Some(ContentTab::Bookmarks) => {
                let selected = self.left_pane.content_panel.active_panel()?.selected()?;
                Some((selected.user_data.clone()?, selected.repo_root().map(str::to_string)))
            }
            // A standalone bookmark in the preview: not a collection's
            // overview (`active_collection_id`) or its steps (`active_tour_name`).
            FocusArea::Main
                if !self.right_pane.overview_active
                    && self.right_pane.active_collection_id.is_none()
                    && self.right_pane.active_tour_name.is_none() =>
            {
                Some((
                    self.right_pane.active_bookmark_id.clone()?,
                    self.right_pane.active_repo_root.clone(),
                ))
            }
            _ => None,
        }
    }

    /// Whether `g` (go to collection) applies to what has focus.
    pub(super) fn can_go_to_collection(&self) -> bool {
        self.collection_jump_source().is_some()
    }

    /// `g`: go to the collection the focused bookmark belongs to, asking which
    /// one when it belongs to several. Returns `false` when no bookmark has
    /// focus, so the key falls through.
    pub(super) fn go_to_bookmark_collection(&mut self) -> bool {
        let Some((bookmark_id, repo_root)) = self.collection_jump_source() else {
            return false;
        };
        let db = self.workspace.db_for(repo_root.as_deref());
        let collections = match db.list_collections_for_bookmark(&bookmark_id) {
            Ok(collections) => collections,
            Err(e) => {
                tracing::warn!(target: "codemark::db", bookmark_id, error = %e, "listing a bookmark's collections failed");
                self.notify(false, format!("Could not look up the bookmark's collections: {e}"));
                return true;
            }
        };
        tracing::debug!(target: "codemark::ui", bookmark_id, n = collections.len(), "go to collection");
        match collections.len() {
            0 => self.notify(false, "This bookmark is in no collection".to_string()),
            1 => {
                let collection = collections.into_iter().next().expect("one collection");
                self.open_collection_on_bookmark(repo_root, &collection, &bookmark_id);
            }
            _ => {
                self.collection_picker =
                    Some(CollectionPicker::new(bookmark_id, repo_root, collections));
            }
        }
        true
    }

    /// Route a key to the open collection picker. Always returns `true` (modal).
    pub(super) fn handle_collection_picker_key(&mut self, key: &KeyEvent) -> bool {
        let Some(picker) = self.collection_picker.as_mut() else { return false };
        match picker.handle_key(key) {
            PickerOutcome::Continue => {}
            PickerOutcome::Cancel => {
                tracing::debug!(target: "codemark::ui", "collection picker cancelled");
                self.collection_picker = None;
            }
            PickerOutcome::Pick(index) => {
                if let Some(picker) = self.collection_picker.take()
                    && let Some(collection) = picker.collections.get(index)
                {
                    self.open_collection_on_bookmark(
                        picker.repo_root,
                        collection,
                        &picker.bookmark_id,
                    );
                }
            }
        }
        true
    }

    /// Show `collection` as if it were opened from the Collections tab, on the
    /// step holding `bookmark_id`: the Content list switches to Collections
    /// with the collection's row selected, and the preview takes focus.
    fn open_collection_on_bookmark(
        &mut self,
        repo_root: Option<String>,
        collection: &Collection,
        bookmark_id: &str,
    ) {
        // A preview queued or still resolving for the bookmark would otherwise
        // land on top of the collection, and a semantic search still running
        // would switch back to its results tab when it lands.
        self.cancel_inflight_preview();
        self.drop_pending_user_search();
        let db = self.workspace.db_for(repo_root.as_deref());
        if !self.right_pane.load_collection_live_at(
            db,
            collection,
            &mut self.session_cache,
            StepTarget::Bookmark(bookmark_id),
        ) {
            // Not among the collection's steps (e.g. archived) or the
            // collection vanished meanwhile.
            tracing::debug!(target: "codemark::ui", collection = %collection.name, bookmark_id, "bookmark is not a step of its collection");
            self.notify(false, format!("Could not open \"{}\" on this bookmark", collection.name));
            return;
        }
        tracing::debug!(target: "codemark::ui", collection = %collection.name, bookmark_id, "opened the bookmark's collection");
        // Only the opened step was resolved live; resolve the rest off the UI
        // thread, as entering a collection does.
        self.spawn_collection_live_resolve();

        // Mirror a keyboard tab switch: the Filters panel contents and the
        // steps tab label depend on the active Content tab.
        let position = self.tab_position(ContentTab::Collections);
        if self.left_pane.content_panel.tabs.selected_index() != position {
            self.left_pane.content_panel.tabs.set_selected(position);
            // Filters are pane-scoped: drop them, and flag the switch so the
            // event loop clears the pane's stored filter too, which would
            // otherwise apply the Bookmarks filter to collection names.
            self.left_pane.content_panel.clear_filters();
            self.left_pane.content_panel.tab_changed.set(true);
        }
        self.refresh_tags();
        self.sync_steps_tab_label();
        // A search, `/` filter or tag/branch filter can hide the collection's
        // row; then the highlight would stay on another collection, which
        // focusing the list would open. Lift what hides it and select again.
        let mut selected = self.select_collection_row(&collection.id, repo_root.as_deref());
        if !selected {
            tracing::debug!(target: "codemark::ui", collection = %collection.name, "collection row hidden; clearing search and filters");
            self.left_pane.search.clear();
            self.clear_search_requests();
            for panel in &mut self.left_pane.filters_panel.panels {
                if let super::TabContent::List(list) = panel {
                    list.deactivate_all();
                }
            }
            if let Some(list) = self.left_pane.content_panel.get_list_panel_mut(position) {
                list.set_filter("");
            }
            self.update_tours_collections();
            selected = self.select_collection_row(&collection.id, repo_root.as_deref());
        }
        if selected {
            self.previewed_selection = Some((ContentTab::Collections, collection.id.clone()));
        }

        self.details_pane_size = super::DetailsPaneSize::Regular;
        self.right_pane.focus_steps();
        self.set_focus(FocusArea::Main);
    }

    /// Select collection `id`'s row on the (active) Collections list. The
    /// cursor move is consumed so the selection poll doesn't re-preview the
    /// row, which would reopen the collection on its overview.
    fn select_collection_row(&mut self, id: &str, repo_root: Option<&str>) -> bool {
        let root = repo_root.map(str::to_string).or_else(|| super::db_repo_root(self.db()));
        let Some(panel) = self.left_pane.content_panel.active_panel_mut() else {
            return false;
        };
        // An untagged source (single-repo rows) belongs to the focused repo,
        // whose rows may still be tagged (e.g. collection search results).
        // Fall back only to rows without a repo tag: a same-id row tagged with
        // another repo is a different collection.
        let selected = panel.select_by_identity(id, root.as_deref())
            || (root.is_some() && panel.select_by_identity(id, None));
        let _ = panel.take_selection_change();
        selected
    }

    /// Forget a semantic user search still waiting for results, so its late
    /// arrival can't switch tabs or steal focus, and stop its spinner.
    fn drop_pending_user_search(&mut self) {
        let Some(tab) = self.pending_user_search_tab() else { return };
        tracing::debug!(target: "codemark::ui", ?tab, "dropping pending search for a collection jump");
        self.active_search_request = self.active_search_request.wrapping_add(1);
        self.pending_user_search = None;
        if let Some(context) = self.search_contexts.get_mut(tab.index()) {
            *context = None;
        }
        self.left_pane.search.set_loading(false);
    }

    pub(super) fn collection_picker_bindings() -> [(&'static str, &'static str); 3] {
        [("↑/↓", "Select collection"), ("Enter", "Open"), ("Esc", "Cancel")]
    }

    pub(super) fn render_collection_picker(&self, area: Rect, buf: &mut Buffer) {
        if let Some(picker) = &self.collection_picker {
            render(picker, area, buf);
        }
    }
}

fn render(picker: &CollectionPicker, area: Rect, buf: &mut Buffer) {
    let palette = crate::theme::palette();
    let width = (area.width.saturating_mul(3) / 5).clamp(30.min(area.width), 60);
    let height =
        (picker.collections.len() as u16 + 3).clamp(5.min(area.height), area.height.min(20));
    let popup = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    Widget::render(Clear, popup, buf);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(" Go to collection ")
        .title_style(Style::default().bold())
        .border_style(Style::default().fg(palette.accent));
    let inner = block.inner(popup);
    block.render(popup, buf);
    if inner.height < 2 {
        return;
    }
    let hint = "↑/↓ select · Enter open · Esc cancel";
    buf.set_line(
        inner.x,
        inner.y,
        &Line::from(Span::styled(hint, Style::default().fg(palette.dim))),
        inner.width,
    );
    let list = Rect { y: inner.y + 1, height: inner.height - 1, ..inner };
    let capacity = list.height as usize;
    let offset = (picker.selected + 1).saturating_sub(capacity);
    for (row, (i, c)) in
        picker.collections.iter().enumerate().skip(offset).take(capacity).enumerate()
    {
        let selected = i == picker.selected;
        let mut spans = vec![
            Span::styled(if selected { "▸ " } else { "  " }, Style::default().fg(palette.accent)),
            Span::styled(
                c.name.clone(),
                if selected { Style::default().bold() } else { Style::default() },
            ),
        ];
        if let Some(branch) = &c.created_branch {
            spans.push(Span::styled(format!(" {branch}"), Style::default().fg(palette.dim)));
        }
        buf.set_line(list.x, list.y + row as u16, &Line::from(spans), list.width);
    }
}
