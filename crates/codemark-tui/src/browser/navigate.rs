//! Following internal `codemark://` links (see [`crate::route`]).
//!
//! A markdown panel holds a followed internal link; after the right pane
//! handles a key, [`BrowserLayout::follow_pending_route`] takes it and
//! navigates. A route names what to show; where it lands depends on what is
//! on screen when it is followed.

use super::BrowserLayout;
use super::right_pane::StepTarget;
use super::tabs::ContentTab;
use crate::route::Route;

impl BrowserLayout {
    /// Navigate to the internal link last followed in the right pane, if any.
    /// Returns whether a link was taken (even one that failed to resolve: the
    /// failure is shown as a notification, which needs a redraw).
    pub(super) fn follow_pending_route(&mut self) -> bool {
        let Some(url) = self.right_pane.take_route() else {
            return false;
        };
        match Route::parse(&url) {
            Some(route) => self.navigate(&route),
            None => {
                tracing::warn!(target: "codemark::ui", %url, "unrecognized codemark link");
                self.notify(false, format!("Unrecognized codemark link: {url}"));
            }
        }
        true
    }

    /// Show `route` in the right pane, focusing it. Failures (an unknown or
    /// ambiguous id) are reported as notifications.
    pub(super) fn navigate(&mut self, route: &Route) {
        tracing::debug!(target: "codemark::ui", %route, "navigating to route");
        let result = match route {
            Route::Bookmark(id) => self.navigate_to_bookmark(id),
            Route::Collection(id) => self.navigate_to_collection(id),
        };
        if let Err(message) = result {
            tracing::debug!(target: "codemark::ui", %route, %message, "route did not resolve");
            self.notify(false, message);
            return;
        }
        // An expanded Details pane hides the preview the route landed in.
        self.details_pane_size = super::DetailsPaneSize::Regular;
        self.right_pane.focus_steps();
        self.set_focus(super::FocusArea::Main);
    }

    /// Open bookmark `id`. Inside a collection (its overview, or its entered
    /// steps) a bookmark that is one of the collection's steps opens on that
    /// step; any other bookmark opens on its own, like `Enter` on the
    /// Bookmarks tab.
    ///
    /// The id is resolved against the whole database first, so a prefix that
    /// is too short or matches several bookmarks is reported rather than
    /// silently opening whichever step happens to match first. The step is
    /// then found by full id in the collection on screen, identified by id
    /// (collection names aren't unique).
    fn navigate_to_bookmark(&mut self, id: &str) -> Result<(), String> {
        let repo_root = self.right_pane.active_repo_root.clone();
        let bookmark = self
            .workspace
            .db_for(repo_root.as_deref())
            .get_bookmark_by_prefix(id)
            .map_err(|e| format!("Could not open bookmark {id}: {e}"))?
            .ok_or_else(|| format!("No bookmark {id}"))?;

        // A preview queued or still resolving for an earlier selection would
        // otherwise land on top of the destination.
        self.cancel_inflight_preview();

        // An entered collection: page to the step already on screen.
        if self.right_pane.show_step_of(&bookmark.id) {
            self.debounce_step_preview();
            return Ok(());
        }

        // A collection overview: enter that collection on the bookmark's step.
        let db = self.workspace.db_for(repo_root.as_deref());
        if self.right_pane.overview_active
            && let Some(collection_id) = self.right_pane.active_collection_id.clone()
            && let Some(collection) = db.get_collection_by_id(&collection_id).ok().flatten()
            && self.right_pane.load_collection_live_at(
                db,
                &collection,
                &mut self.session_cache,
                StepTarget::Bookmark(&bookmark.id),
            )
        {
            tracing::debug!(
                target: "codemark::ui",
                collection = %collection.name,
                id = %bookmark.id,
                "route opens a collection step"
            );
            // Only the opened step was resolved live; resolve the rest off
            // the UI thread, as entering a collection does.
            self.spawn_collection_live_resolve();
            return Ok(());
        }

        tracing::debug!(target: "codemark::ui", id = %bookmark.id, "route opens a bookmark");
        self.right_pane.load_bookmark_live(db, &bookmark.id, &mut self.session_cache);
        // Deleted between the lookup and the load: the pane was cleared.
        if self.right_pane.active_bookmark_id.as_deref() != Some(bookmark.id.as_str()) {
            return Err(format!("Bookmark {id} no longer exists"));
        }
        self.select_routed_row(ContentTab::Bookmarks, &bookmark.id);
        Ok(())
    }

    /// Show collection `id`'s overview.
    fn navigate_to_collection(&mut self, id: &str) -> Result<(), String> {
        let repo_root = self.right_pane.active_repo_root.clone();
        let db = self.workspace.db_for(repo_root.as_deref());
        let collection = db
            .get_collection_by_id_prefix(id)
            .map_err(|e| format!("Could not open collection {id}: {e}"))?
            .ok_or_else(|| format!("No collection {id}"))?;
        self.cancel_inflight_preview();
        let db = self.workspace.db_for(repo_root.as_deref());
        self.right_pane.load_collection_overview(db, &collection.id);
        // Deleted between the lookup and the load: the pane was cleared.
        if self.right_pane.active_collection_id.as_deref() != Some(collection.id.as_str()) {
            return Err(format!("Collection {id} no longer exists"));
        }
        self.select_routed_row(ContentTab::Collections, &collection.id);
        Ok(())
    }

    /// Point the Content list at the item a route opened, so the highlighted
    /// row matches the right pane. Only when `tab` is the list on screen: a
    /// route doesn't switch tabs. A row hidden by a filter or search stays
    /// unselected; the preview still shows the destination.
    ///
    /// The cursor move is consumed rather than left for the selection-change
    /// poll, and recorded as previewed, so neither re-previews the row (which
    /// would reload what the route just opened).
    fn select_routed_row(&mut self, tab: ContentTab, id: &str) {
        if self.active_content_tab() != Some(tab) {
            return;
        }
        let repo_root = self.right_pane.active_repo_root.clone();
        let Some(panel) = self.left_pane.content_panel.active_panel_mut() else {
            return;
        };
        // Fall back only to rows without a repo tag: a same-id row tagged with
        // another repo is a different item than the one the route opened.
        let selected = panel.select_by_identity(id, repo_root.as_deref())
            || (repo_root.is_some() && panel.select_by_identity(id, None));
        let _ = panel.take_selection_change();
        tracing::debug!(target: "codemark::ui", ?tab, id, selected, "route selects its list row");
        if selected {
            self.previewed_selection = Some((tab, id.to_string()));
        }
    }
}
