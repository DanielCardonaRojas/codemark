//! Following internal `codemark://` links (see [`crate::route`]).
//!
//! A markdown panel holds a followed internal link; after the right pane
//! handles a key, [`BrowserLayout::follow_pending_route`] takes it and
//! navigates. A route names what to show; where it lands depends on what is
//! on screen when it is followed.

use super::BrowserLayout;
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
    /// silently opening whichever step happens to match first.
    fn navigate_to_bookmark(&mut self, id: &str) -> Result<(), String> {
        let repo_root = self.right_pane.active_repo_root.clone();
        let db = self.workspace.db_for(repo_root.as_deref());
        let bookmark = db
            .get_bookmark_by_prefix(id)
            .map_err(|e| format!("Could not open bookmark {id}: {e}"))?
            .ok_or_else(|| format!("No bookmark {id}"))?;

        let step = self.right_pane.active_tour_name.clone().and_then(|tour_name| {
            let collection = db.get_collection_by_name(&tour_name).ok().flatten()?;
            let bookmarks = db.list_bookmarks_in_collection(&collection.id).unwrap_or_default();
            let step = bookmarks.iter().position(|bm| bm.id == bookmark.id)?;
            Some((tour_name, step))
        });

        // A preview queued or still resolving for an earlier selection would
        // otherwise land on top of the destination.
        self.cancel_inflight_preview();
        let db = self.workspace.db_for(repo_root.as_deref());
        match step {
            Some((tour_name, step)) => {
                tracing::debug!(
                    target: "codemark::ui",
                    collection = %tour_name,
                    step,
                    "route opens a collection step"
                );
                self.right_pane.load_tour_live_at(db, &tour_name, &mut self.session_cache, step);
                // Only the opened step was resolved live; resolve the rest off
                // the UI thread, as entering a collection does.
                self.spawn_collection_live_resolve();
            }
            None => {
                tracing::debug!(target: "codemark::ui", id = %bookmark.id, "route opens a bookmark");
                self.right_pane.load_bookmark_live(db, &bookmark.id, &mut self.session_cache);
            }
        }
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
        Ok(())
    }
}
