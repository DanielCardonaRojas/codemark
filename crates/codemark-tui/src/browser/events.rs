//! Event handling for the Browser layout.
//!
//! This module splits the monolithic `handle_event` into smaller, focused methods
//! organized by event type: tick, app-level, mouse, key, and delegation.

use std::sync::Arc;

use crate::component::{Component, HealthStatus, PanelItem};
use crate::event::Event;
use codemark_core::engine::resolution::LiveUIStatus;
use codemark_core::parser::languages::Language;
use codemark_core::query::classifier::get_node_icon;
use codemark_core::query::summarizer;

use super::{
    BrowserLayout, ConfirmDialog, ContentTab, ContextTab, DetailsPaneSize, DialogAction, FocusArea,
    HealNotification, RightPaneFocus, RightPaneSize, TabContent, shorten_path,
};

/// Quiet time after the last external write before the panels reload, so a
/// burst of CLI calls rebuilds once. Wall-clock, not ticks: the tick rate is
/// configured by the caller (100 ms in the app).
pub(super) const EXTERNAL_WRITE_SETTLE: std::time::Duration = std::time::Duration::from_millis(500);
/// Time without key/mouse input before an external-write reload may run, so
/// the lists never rebuild while the user is navigating them.
pub(super) const INPUT_IDLE: std::time::Duration = std::time::Duration::from_secs(1);

/// Per-database markers the external-write poll compares against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ChangeMarkers {
    /// `PRAGMA data_version`: moves on any other connection's commit.
    pub(super) data: i64,
    /// The trigger-maintained `content_version` (`None` if unavailable).
    pub(super) content: Option<i64>,
    /// This connection's `total_changes()`, to recognize its own writes.
    pub(super) own_changes: u64,
}

impl ChangeMarkers {
    /// Read the current markers of `db`.
    pub(super) fn read(db: &codemark_core::storage::db::Database) -> Option<Self> {
        Some(Self {
            data: db.data_version().ok()?,
            content: db.content_version().ok(),
            own_changes: db.conn().total_changes(),
        })
    }
}

/// What [`BrowserLayout::reload_from_disk`] re-reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReloadScope {
    /// Only the databases: another process wrote to one.
    Db,
    /// The databases plus the auth registry, installed grammars and git HEAD:
    /// the terminal regained focus.
    Full,
}

impl BrowserLayout {
    /// Handle an event, dispatching to the appropriate sub-handler.
    pub fn handle_event(&mut self, event: &Event) -> bool {
        if matches!(event, Event::Key(_) | Event::Mouse(_) | Event::Paste(_)) {
            self.last_input_at = std::time::Instant::now();
        }

        // A modal dialog captures all key/mouse input while visible. Tick and
        // app-level events still fall through so background tasks keep updating.
        if self.has_active_dialog() {
            match event {
                Event::Key(key) => return self.handle_dialog_key(key),
                Event::Mouse(mouse) => {
                    self.handle_comment_draft_mouse(mouse);
                    return true;
                }
                // A paste goes into the open modal (the branch picker's
                // filter or the comment draft), never the search bar behind it.
                Event::Paste(text) => {
                    if let Some(picker) = self.branch_picker.as_mut() {
                        picker.push_str(text);
                    } else if let Some(input) = self.tag_input.as_mut() {
                        input.push_str(text);
                    } else {
                        self.paste_into_comment_draft(text);
                    }
                    return true;
                }
                _ => {}
            }
        }

        if matches!(event, Event::Tick) {
            return self.handle_tick_event();
        }

        if let Some(handled) = self.handle_app_event(event) {
            return handled;
        }

        // Bookmark creation mode owns the search bar, the Files list and the
        // file preview's bookmark keys; the rest falls through.
        if self.finder.is_some() {
            if let Event::Mouse(_) = event {
                return self.handle_finder_mouse(event);
            }
            if let Event::Key(key) = event
                && let Some(handled) = self.handle_finder_key(key)
            {
                return handled;
            }
        }

        if let Event::Mouse(_) = event {
            self.handle_mouse_focus(event);
        }

        if let Event::Key(key) = event
            && let Some(handled) = self.handle_key_event(key)
        {
            return handled;
        }

        if self.handle_delegation(event) {
            return true;
        }

        // Enter on a collection/tour overview enters the bookmarks flow (or pulls
        // a remote tour), mirroring Enter on the Content list. It runs only after
        // delegation so a focused overview link still opens on Enter; otherwise
        // the overview markdown panel swallows the key and Enter does nothing.
        if let Event::Key(key) = event
            && key.code == ratatui::crossterm::event::KeyCode::Enter
            && self.focus == FocusArea::Main
            && self.right_pane.overview_active
            && self.enter_active_overview()
        {
            return true;
        }

        // `←`/`→` page an entered collection's steps while its pager is
        // drawn, and switch columns otherwise. After delegation so a pane that
        // uses the arrows itself (the search input, the code preview's column
        // cursor) keeps them.
        if let Event::Key(key) = event
            && key.modifiers.is_empty()
            && self.should_handle_keybindings()
        {
            let right = match key.code {
                ratatui::crossterm::event::KeyCode::Right => Some(true),
                ratatui::crossterm::event::KeyCode::Left => Some(false),
                _ => None,
            };
            if let Some(right) = right {
                if self.arrows_page_steps() {
                    // Consumed even at either end, so `←` on the first step
                    // doesn't jump columns mid-paging.
                    self.right_pane.page_step(right);
                    self.debounce_step_preview();
                    return true;
                }
                if self.focus_column(right) {
                    return true;
                }
            }
        }

        if let Event::Key(key) = event
            && key.code == ratatui::crossterm::event::KeyCode::Esc
            && self.focus == FocusArea::Main
        {
            self.set_focus(FocusArea::ContentPanel);
            return true;
        }

        false
    }

    /// Enter the collection/tour currently shown as a right-pane overview,
    /// switching from the overview to the per-step bookmarks flow. For a remote
    /// (not-yet-pulled) tour overview, this pulls the tour instead. Returns
    /// whether anything was activated.
    ///
    /// Mirrors Enter on the Collections / Tours content list (see
    /// [`activate_content_selection`](Self::activate_content_selection)) so the
    /// overview preview is actionable once the right pane is focused.
    fn enter_active_overview(&mut self) -> bool {
        if let Some(tour_name) = self.right_pane.active_tour_name.clone() {
            tracing::debug!(
                target: "codemark::ui",
                %tour_name,
                "entering collection overview -> bookmarks flow"
            );
            self.right_pane.load_tour_live(
                self.workspace.db_for(self.right_pane.active_repo_root.as_deref()),
                &tour_name,
                &mut self.session_cache,
            );
            // Only the first step was resolved live; resolve the rest off the UI
            // thread so entering the collection stays snappy.
            self.spawn_collection_live_resolve();
            self.right_pane.focus_steps();
            return true;
        }
        if let Some(remote_id) = self.right_pane.active_remote_tour_id.clone() {
            tracing::debug!(
                target: "codemark::ui",
                %remote_id,
                "entering remote tour overview -> pull"
            );
            self.start_pull_tour(remote_id);
            return true;
        }
        false
    }

    // ── Tick events ──────────────────────────────────────────────────────

    /// Advance spinner animations, fire debounced previews, and process deferred clears.
    fn handle_tick_event(&mut self) -> bool {
        // The tick counter must always advance: it drives both the list spinners
        // and the debounce clock for background previews.
        self.tick_count = self.tick_count.wrapping_add(1);

        let mut dirty = false;

        // Fire a debounced bookmark preview once the selection has settled.
        if self.maybe_spawn_pending_preview() {
            dirty = true;
        }

        // Likewise for a file picked in bookmark creation mode.
        if self.maybe_spawn_file_preview() {
            dirty = true;
        }

        // Re-render a collection/tour step preview once pager movement settles.
        if self.maybe_update_pending_step_preview() {
            dirty = true;
        }

        // Reveal the loading indicator only if a resolve outlives the grace
        // period — fast/cached resolves apply their result first, so the previous
        // preview stays on screen and nothing flashes.
        if let Some((label, since)) = &self.inflight_preview
            && !self.right_pane.is_loading()
            && self.tick_count.wrapping_sub(*since) >= super::PREVIEW_LOADING_GRACE_TICKS
        {
            let label = label.clone();
            self.right_pane.begin_loading(label);
            dirty = true;
        }

        // Another process (the CLI, an agent's skill) wrote to a database:
        // rebuild the panels once the writes go quiet.
        if self.poll_external_writes() {
            dirty = true;
        }

        // Agent answers and delivery status on the open step's threads. The
        // panel reload above ignores agent tables on purpose; this doesn't.
        if self.poll_agent_bridge() {
            dirty = true;
        }

        // Animate the right-pane "Loading preview…" spinner while resolving.
        if self.right_pane.is_loading() {
            self.right_pane.advance_loading_spinner();
            dirty = true;
        }

        // Animate the search bar spinner while a search is in progress.
        if self.left_pane.search.is_loading() {
            self.left_pane.search.advance_spinner();
            dirty = true;
        }

        if self.spinning_items.is_empty() {
            return dirty;
        }

        // Check if a deferred clear is due
        if let Some(clear_at) = self.spinner_clear_at
            && self.tick_count >= clear_at
        {
            self.finish_clear_spinners();
            return true;
        }

        const SPINNER_FRAMES: &[&str] = &[
            "\u{28cb}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}",
            "\u{2827}", "\u{2807}", "\u{280f}",
        ];
        let frame = SPINNER_FRAMES[self.tick_count % SPINNER_FRAMES.len()];
        for item in &self.spinning_items {
            if let Some(panel) = self.left_pane.content_panel.get_list_panel_mut(item.tab_index) {
                panel.update_item_spinner(&item.user_data_key, Some(frame));
            }
        }
        true
    }

    /// Notice writes another process committed to any open database and
    /// rebuild the panels from disk, so a collection an agent creates through
    /// the CLI shows up without the terminal losing and regaining focus (which
    /// never happens to a TUI kept in a split pane).
    ///
    /// On every tick this reads each database's
    /// `PRAGMA data_version` — an in-memory read that moves only on another
    /// connection's commits, so the TUI's own writes never trigger it — and,
    /// when that moved, the `content_version` counter, so commits to tables no
    /// view shows (agent heartbeats) are ignored. A change
    /// is debounced: the reload runs once no further change has been seen for
    /// [`EXTERNAL_WRITE_SETTLE`], so a burst of CLI calls rebuilds once, and
    /// it waits while a dialog, the search bar or the filter input is open, or
    /// until input has been
    /// idle for [`INPUT_IDLE`], so the lists never shift under the user's
    /// cursor. Returns whether a reload ran.
    fn poll_external_writes(&mut self) -> bool {
        let now = std::time::Instant::now();
        if self.external_write_seen() {
            self.pending_external_reload = Some(now);
        }
        let Some(changed_at) = self.pending_external_reload else { return false };
        if now.duration_since(changed_at) < EXTERNAL_WRITE_SETTLE
            || now.duration_since(self.last_input_at) < INPUT_IDLE
            || self.has_active_dialog()
            || !self.should_handle_keybindings()
            || self.focus == FocusArea::Search
        {
            return false;
        }
        tracing::debug!(target: "codemark::db", "external database write; reloading panels");
        self.reload_from_disk(ReloadScope::Db);
        true
    }

    /// Read every open database's change markers into the baseline and report
    /// whether any displayed content moved. A database seen for the first time
    /// only records its markers: there is nothing stale to reload yet.
    ///
    /// `data_version` is the near-free gate; only when it moves is the
    /// trigger-maintained `content_version` read, so commits that touch no
    /// displayed table (agent-session heartbeats, embeddings) never reload.
    /// A database without the counter (it failed to install) falls back to
    /// treating every commit as a change.
    pub(super) fn external_write_seen(&mut self) -> bool {
        self.absorb_own_writes();
        let mut changed = false;
        for (_, db) in self.workspace.dbs() {
            let Ok(data) = db.data_version() else { continue };
            let own = db.conn().total_changes();
            let path = db.path().to_path_buf();
            let previous = self.db_versions.get(&path).copied();
            if previous.is_some_and(|prev| prev.data == data) {
                continue;
            }
            let content = db.content_version().ok();
            self.db_versions.insert(path, ChangeMarkers { data, content, own_changes: own });
            let Some(prev) = previous else { continue };
            if content.is_none() || content != prev.content {
                tracing::debug!(
                    target: "codemark::db",
                    path = %db.path().display(),
                    previous_content = ?prev.content,
                    ?content,
                    "displayed content changed by another process"
                );
                changed = true;
            }
        }
        changed
    }

    /// Fold this connection's own writes into the content baseline, so a
    /// later commit from another connection isn't blamed for them.
    ///
    /// Own writes leave `data_version` alone but bump `content_version`;
    /// `total_changes` (an in-memory counter) says they happened. The tick
    /// poll calls this first, but a write that hands work to another
    /// connection must call it itself before doing so: saving a comment that
    /// @mentions an agent starts the inbox worker, whose commit lands before
    /// the next tick, and the poll would then take the comment for another
    /// process's write and rebuild every panel.
    pub(super) fn absorb_own_writes(&mut self) {
        for (_, db) in self.workspace.dbs() {
            let Ok(data) = db.data_version() else { continue };
            let own = db.conn().total_changes();
            let path = db.path().to_path_buf();
            let Some(prev) = self.db_versions.get(&path).copied() else { continue };
            if prev.data != data || prev.own_changes == own {
                continue;
            }
            let content = db.content_version().ok();
            // A foreign commit landing between the two reads would be folded
            // into this baseline and never reloaded: accept the new content
            // counter only if `data_version` hasn't moved, otherwise keep the
            // old baseline so the next poll sees it.
            if db.data_version().ok() == Some(data) {
                tracing::trace!(target: "codemark::db", path = %path.display(), ?content, "own writes absorbed into the content baseline");
                self.db_versions.insert(path, ChangeMarkers { content, own_changes: own, ..prev });
            }
        }
    }

    /// Re-read what may have changed behind the TUI's back and rebuild the
    /// panels, keeping an active search narrowing in place.
    ///
    /// [`ReloadScope::Full`] (terminal refocus) also reloads what only
    /// changes outside the database: the auth registry, installed grammars and
    /// the git HEAD. [`ReloadScope::Db`] (an external database write) skips
    /// those.
    pub(super) fn reload_from_disk(&mut self, scope: ReloadScope) {
        // The panel rebuild below baselines the change markers before it
        // reads (see `refresh_all_panels_inner`), so the poll won't repeat
        // this reload yet still catches a write that lands while it runs.
        self.pending_external_reload = None;

        // Results computed from the pre-reload state must not land on the
        // rebuilt panels: advance the health epoch so an older live-health
        // batch is dropped on arrival, and drop any in-flight bookmark
        // preview. (A `Full` reload repeats both in `forget_grammar_state`.)
        self.health_generation = self.health_generation.wrapping_add(1);
        let preview_was_loading = self.pending_preview.is_some() || self.inflight_preview.is_some();
        self.cancel_inflight_preview();

        if scope == ReloadScope::Full {
            // The user may have logged in or out via the CLI. Reload the
            // registry and update Tours tab visibility.
            if let Ok(registry) = codemark_core::storage::registry::open_registry() {
                self.registry = registry;
            }
            // The user may also have installed or removed a WASM grammar via
            // `codemark languages add`/`remove`. Only a real change drops the
            // parse caches.
            self.forget_grammar_state(false);
            self.update_tours_tab_visibility();

            // Leaving the terminal is the only way the git HEAD moves while a
            // collection stays open (an external branch switch). Refresh the
            // cached HEAD now — before the panel rebuild below re-resolves the
            // open collection's steps — so their health projects against the
            // current checkout. Paging itself no longer refreshes HEAD (that
            // subprocess was the source of the navigation lag), so this is
            // where a branch change gets reflected in the pager dots.
            self.right_pane.refresh_head_commit(self.workspace.focus_db());
        }

        // A plain `refresh_all_panels` rebuilds the Bookmarks/Collections
        // lists from the full DB set, which would drop any active search
        // narrowing (the query text lingers in the search bar but the list
        // reverts to unfiltered). Preserve the search-active panel instead,
        // so the filtered results stay put with no full-list flicker.
        self.refresh_all_panels_preserving_search();
        // Preserving keeps the rows captured before the reload, which may
        // reference bookmarks/collections the CLI deleted meanwhile. Prune
        // those stale rows in place (across all search-active panels, not just
        // the visible tab) so selecting one can't open a missing item; the
        // narrowed list stays put.
        self.reconcile_preserved_search_rows();

        // A preview that was still loading for the selected row was cancelled
        // above, and the rebuild only re-renders what was already on screen:
        // ask again for the selection so the right pane doesn't keep showing
        // the previous item.
        if preview_was_loading {
            self.update_content_live_preview();
        }
    }

    /// Live comments: when another process wrote to the database of the
    /// step on screen (`PRAGMA data_version` moved), reload that step's
    /// comments and agent state; when the step changed, load its agent
    /// state. Every 20 ticks (5 s) threads waiting on an agent are rebuilt so
    /// "offline" and "no answer yet" appear without a write. Returns whether
    /// anything on screen changed.
    ///
    /// Most commits another process makes are agent heartbeats (each running
    /// agent's, and the inbox worker's every 5 s), so a moved `data_version`
    /// only re-reads the step's comments and agent state — cheap queries —
    /// and re-renders the step's markdown, off the UI thread, only when its
    /// comments actually changed.
    fn poll_agent_bridge(&mut self) -> bool {
        // Every 5 s: mirror the repo's Claude Code sessions (so they read as
        // live and @mentions reach them) and write any reply still queued for
        // one to its inbox, on a background thread.
        if self.tick_count.is_multiple_of(20) {
            let db = self.workspace.db_for(self.right_pane.active_repo_root.as_deref());
            super::agent_picker::run_inbox_in_background(db.path().to_path_buf());
        }
        if self.right_pane.current_step_bookmark_id().is_none() {
            return false;
        }
        let db = self.workspace.db_for(self.right_pane.active_repo_root.as_deref());
        let Ok(version) = db.data_version() else { return false };
        let path = db.path().to_path_buf();
        let previous = self.bridge_seen.replace((path.clone(), version));
        match previous {
            Some((p, v)) if p == path && v != version => {
                tracing::debug!(target: "codemark::agent", version, "database changed; checking step comments");
                let outcome = self.right_pane.reload_step_comments_if_changed(db);
                if outcome.comments_changed {
                    self.spawn_step_markdown_task();
                }
                outcome.redraw
            }
            _ if !self.right_pane.agent_states_current() => {
                if self.right_pane.reload_agent_states(db) {
                    self.right_pane.refresh_inline_comments();
                }
                true
            }
            _ if self.tick_count.is_multiple_of(20) && self.right_pane.has_agent_threads() => {
                self.right_pane.refresh_inline_comments();
                true
            }
            _ => false,
        }
    }

    /// If a debounced preview request is due, spawn the background resolve.
    /// Returns true if a task was spawned (so the frame is marked dirty).
    fn maybe_spawn_pending_preview(&mut self) -> bool {
        let due = matches!(&self.pending_preview, Some((_, _, _, due)) if self.tick_count >= *due);
        if !due {
            return false;
        }
        if let Some((bookmark_id, label, repo_root, _)) = self.pending_preview.take() {
            self.spawn_preview_task(bookmark_id, repo_root);
            // Track when the resolve started so the loading indicator can be
            // deferred past the grace period.
            self.inflight_preview = Some((label, self.tick_count));
            return true;
        }
        false
    }

    /// Render (or defer) the step preview after a pager move.
    ///
    /// The pager dots already moved instantly inside `right_pane.handle_event`;
    /// only the lag-prone re-render (file read + syntax highlight + markdown) is
    /// handled here. A discrete press — one that follows a quiet gap — renders
    /// immediately so a single step forward stays snappy. During a held key the
    /// repeats land every tick, so the synchronous render is deferred to
    /// [`maybe_update_pending_step_preview`] and runs once movement settles,
    /// rather than blocking the UI on every intermediate step.
    pub(super) fn debounce_step_preview(&mut self) {
        if !self.right_pane.needs_preview_update {
            return;
        }
        self.right_pane.needs_preview_update = false;

        let settled = self
            .last_step_move_tick
            .is_none_or(|t| self.tick_count.wrapping_sub(t) >= super::STEP_MOVE_SETTLE_TICKS);
        self.last_step_move_tick = Some(self.tick_count);

        if settled {
            // Discrete press: render now for immediate feedback.
            self.step_preview_dirty = false;
            self.render_step_preview();
        } else {
            // Mid-hold: defer until the repeats stop.
            self.step_preview_dirty = true;
        }
    }

    /// Render the current step: update the code pane inline (cheap — file read +
    /// cached highlight) and kick off the expensive Info/Details/Comments
    /// markdown render on a background task. Splitting the work this way is what
    /// keeps paging snappy: the pane the user watches updates instantly while the
    /// git-projection + handlebars markdown never blocks the event loop.
    fn render_step_preview(&mut self) {
        self.right_pane.update_step_code();
        self.spawn_step_markdown_task();
    }

    /// Spawn a background task that renders the current step's Info/Details/
    /// Comments markdown and posts it back as [`Event::StepPreviewReady`].
    ///
    /// The render is pure computation — it needs only the repo path (for git
    /// ancestry projection), the step's bookmark + resolutions, HEAD, and the
    /// cached template strings — so no database handle crosses the thread
    /// boundary. Mirrors [`spawn_preview_task`](Self::spawn_preview_task) for the
    /// single-bookmark preview.
    fn spawn_step_markdown_task(&mut self) {
        let Some((bm, resolutions)) = self.right_pane.current_step_render_input() else {
            return;
        };
        // Take a fresh render id so a result from an earlier task (same bookmark,
        // older state) is superseded and dropped on arrival.
        let request_id = self.right_pane.next_step_preview_request();
        let db = self.workspace.db_for(self.right_pane.active_repo_root.as_deref());
        let repo_path = db.path().parent().unwrap_or_else(|| db.path()).to_path_buf();
        let head = self.right_pane.head_commit().map(|s| s.to_string());
        let (show_tpl, details_tpl, comments_tpl) = self.right_pane.markdown_templates();
        let event_handler = self.event_handler.clone();
        let bookmark_id = bm.id.clone();

        tokio::task::spawn_blocking(move || {
            let head_ref = head.as_deref();
            let render = |tpl: &str| {
                super::right_pane::render_bookmark_markdown_at(
                    &repo_path,
                    &bm,
                    &resolutions,
                    tpl,
                    head_ref,
                )
            };
            let markdown = super::StepPreviewMarkdown {
                info_markdown: render(&show_tpl),
                details_markdown: render(&details_tpl),
                comments_markdown: render(&comments_tpl),
            };
            let _ = event_handler.send(Event::StepPreviewReady {
                request_id,
                bookmark_id,
                markdown: Box::new(markdown),
            });
        });
    }

    /// Render a deferred step preview once pager movement has settled (a full
    /// quiet window since the last move). Returns true if a redraw is needed.
    /// `update_preview` reads the current pager position, so it renders the
    /// step the user landed on.
    /// Render a step deferred by fast paging right away. Comment keys call
    /// this first so the bookmark they act on is the one on screen, not the
    /// step the pager moved to while its code was still pending.
    pub(super) fn flush_pending_step_preview(&mut self) {
        if self.step_preview_dirty {
            self.step_preview_dirty = false;
            self.render_step_preview();
        }
    }

    fn maybe_update_pending_step_preview(&mut self) -> bool {
        if !self.step_preview_dirty {
            return false;
        }
        let still_moving = self
            .last_step_move_tick
            .is_some_and(|t| self.tick_count.wrapping_sub(t) < super::STEP_MOVE_SETTLE_TICKS);
        if still_moving {
            return false;
        }
        self.step_preview_dirty = false;
        self.render_step_preview();
        true
    }

    // ── App-level events (search results, heal complete, etc.) ───────────

    /// Handle application-specific events (search results, errors, sync, remote tours).
    ///
    /// Returns `Some(true)` if the event was handled, `None` if not matched.
    fn handle_app_event(&mut self, event: &Event) -> Option<bool> {
        match event {
            Event::SearchResults { request_id, hits } => {
                self.settle_user_search(*request_id);
                // Apply the latest user search, or any in-flight reconcile re-run
                // (which may not be the newest request when two panels reconcile
                // at once).
                if *request_id == self.active_search_request
                    || self.is_reconcile_request(*request_id)
                {
                    self.apply_search_results(*request_id, hits);
                }
                Some(true)
            }
            Event::CollectionSearchResults { request_id, hits } => {
                self.settle_user_search(*request_id);
                if *request_id == self.active_search_request
                    || self.is_reconcile_request(*request_id)
                {
                    self.apply_collection_search_results(*request_id, hits);
                }
                Some(true)
            }
            Event::SearchError { request_id, msg } => {
                self.settle_user_search(*request_id);
                if let Some(idx) = self.take_reconcile_target(*request_id) {
                    // A background semantic reconcile failed. Refresh the panel from
                    // current DB records so deleted/renamed rows still reconcile, but
                    // the semantic membership can't be recomputed, so surface the
                    // error rather than presenting the id-only refresh as a fresh
                    // reconcile — the shown results may no longer match the query.
                    if self.refresh_search_panel_by_id(idx) {
                        self.update_content_live_preview();
                    }
                    self.left_pane.search.set_error(format!("Search refresh failed: {msg}"));
                } else if *request_id == self.active_search_request {
                    self.left_pane.search.set_error(msg.clone());
                }
                Some(true)
            }
            Event::FocusGained => {
                // A branch may have been checked out (or a worktree removed)
                // while away; re-list worktrees before the reload re-opens
                // the collection.
                self.right_pane.invalidate_worktrees();
                self.reload_from_disk(ReloadScope::Full);
                Some(true)
            }
            Event::HealComplete(msg, success) => {
                self.pending_notification =
                    Some(HealNotification { message: msg.clone(), success: *success });
                self.schedule_clear_spinners();
                // A heal rewrites bookmark resolutions/health in the database
                // without emitting a per-bookmark live-health batch, so refresh
                // any open collection's pager dots from the updated records. This
                // runs regardless of `success`: a partial heal reports failure yet
                // still mutated the bookmarks that did resolve. It no-ops when no
                // collection is open.
                self.right_pane.refresh_step_health(self.workspace.focus_db());
                self.right_pane.refresh_overview_health(self.workspace.focus_db());
                Some(true)
            }
            Event::TransferPlanned(planned) => {
                self.on_transfer_planned(planned);
                Some(true)
            }
            Event::EmbeddingsRefreshed => {
                // Re-run any preserved search (a no-op without one).
                self.reconcile_preserved_search_rows();
                Some(true)
            }
            Event::SyncComplete(msg, success) => {
                self.pending_notification =
                    Some(HealNotification { message: msg.clone(), success: *success });
                self.schedule_clear_spinners();
                // A sync round-trip exercises the server credentials, so the
                // login state (and thus Tours-tab visibility) may have changed
                // since this is the only runtime path that talks to the server
                // without otherwise refreshing the panels.
                self.update_tours_tab_visibility();
                // A pull can update bookmark records for an open collection (and a
                // partial pull reports failure yet still writes some), so refresh
                // its pager dots unconditionally; no-ops when no collection is open.
                self.right_pane.refresh_step_health(self.workspace.focus_db());
                self.right_pane.refresh_overview_health(self.workspace.focus_db());
                Some(true)
            }
            Event::TourPullFinished(tour_id) => {
                // The pull task settled; release the in-flight guard so a
                // follow-up activation of this tour is accepted again. Keyed by
                // tour id, so an overlapping pull of a different tour keeps its
                // own guard until its own task finishes.
                self.pulling_tour_ids.remove(tour_id);
                Some(true)
            }
            Event::RemoteToursLoaded(tours, scope) => {
                if *scope != self.pending_remote_repos {
                    return Some(true);
                }
                self.cached_remote_tours = tours.clone();
                self.rebuild_tours_panel();
                // The list now includes remote tours that weren't available when
                // the tab was first shown (the fetch is async), so the initially
                // selected item never got a preview. Render it now; otherwise it
                // stays blank until the user moves the selection.
                self.update_content_live_preview();
                Some(true)
            }
            Event::RemoteToursFetchError(msg) => {
                self.pending_notification = Some(HealNotification {
                    message: format!("Failed to fetch tours: {}", msg),
                    success: false,
                });
                Some(true)
            }
            Event::LiveHealthBatch { generation, repo_root, batch } => {
                // Drop results from a superseded epoch: a grammar refresh on
                // FocusGained bumps `health_generation`, so a batch computed with
                // the old grammar must not overwrite the freshly-refreshed panels.
                if *generation != self.health_generation {
                    return Some(false);
                }
                for (bookmark_id, status, checkout) in batch {
                    let health = *status;
                    // Cache so subsequent panel rebuilds (e.g. a tag/branch filter)
                    // render the resolved dot instead of flashing back to Unknown
                    // and re-resolving the bookmark against the file. Keyed by
                    // (repo_root, id) so two checked repos with the same bookmark
                    // id keep their own dot (the batch carries its repo's root).
                    self.bookmark_live_health
                        .insert(super::health_key(repo_root.as_deref(), bookmark_id), health);
                    let bookmarks_pos = self.tab_position(ContentTab::Bookmarks);
                    if let Some(panel) =
                        self.left_pane.content_panel.get_list_panel_mut(bookmarks_pos)
                    {
                        panel.update_item_health(repo_root.as_deref(), bookmark_id, health);
                    }
                    // Mirror the live status into the open step so the preview
                    // border label and pager dots stay in sync with the list dots.
                    // The dot was computed in the bookmark's own checkout
                    // (the worktree of *some* collection holding it). Mirror it
                    // only when that is the checkout the open view reads, so a
                    // bookmark shared by a main-branch and a feature-branch
                    // collection can't overwrite one with the other's result.
                    let active_repo = self.right_pane.active_repo_root.as_deref();
                    let match_repo = repo_root.as_deref() == active_repo || active_repo.is_none();
                    let shown =
                        self.right_pane.steps_data.iter().any(|s| s.bookmark.id == *bookmark_id);
                    if !(match_repo && shown) {
                        continue;
                    }
                    // Compare with the checkout the worker actually read.
                    if *checkout != self.right_pane.active_checkout {
                        continue;
                    }
                    for step in &mut self.right_pane.steps_data {
                        if step.bookmark.id == *bookmark_id {
                            step.health = health;
                        }
                    }
                }
                Some(true)
            }
            Event::CollectionHealthBatch { generation, repo_root, batch } => {
                if *generation != self.health_generation {
                    return Some(false);
                }
                for (collection_id, status) in batch {
                    // `None` = the collection has no live bookmarks (empty or
                    // all-archived): cache Unknown so a previously-computed
                    // Exact/Drifted/Broken can't linger and override persisted
                    // health across rebuilds.
                    let health = status.unwrap_or(HealthStatus::Unknown);
                    // Cache so subsequent panel rebuilds render the live status
                    // instead of flashing back to the persisted snapshot. Keyed by
                    // (repo_root, id) so two checked repos with the same collection
                    // id keep their own dot (the batch carries its repo's root).
                    self.collection_live_health
                        .insert(super::health_key(repo_root.as_deref(), collection_id), health);
                    // A collection appears in both the Collections and Tours tabs,
                    // so update both dots (no-op where the panel/item is absent).
                    for idx in [
                        self.tab_position(ContentTab::Collections),
                        self.tab_position(ContentTab::Tours),
                    ] {
                        if let Some(panel) = self.left_pane.content_panel.get_list_panel_mut(idx) {
                            panel.update_item_health(repo_root.as_deref(), collection_id, health);
                        }
                    }
                    // Keep the open overview's border label in sync. An empty
                    // collection has no health signal, so it shows no label.
                    let active_repo = self.right_pane.active_repo_root.as_deref();
                    let match_repo = repo_root.as_deref() == active_repo || active_repo.is_none();
                    if self.right_pane.overview_active
                        && self.right_pane.active_collection_id.as_deref() == Some(collection_id)
                        && match_repo
                    {
                        self.right_pane.overview_health = status.map(HealthStatus::from);
                    }
                }
                Some(true)
            }
            Event::PreviewReady { request_id, repo_root, payload } => {
                // Drop stale results: the selection moved on since this resolve
                // was spawned, so a newer request supersedes it.
                if *request_id == self.active_preview_request {
                    self.inflight_preview = None;
                    self.right_pane.apply_preview((**payload).clone());
                    // `apply_preview` has no db, so record the previewed bookmark's
                    // owning repo here (mirrors the synchronous `load_bookmark_live`
                    // path) so a later right-pane refresh/action resolves against the
                    // right db under multi-select instead of a stale repo.
                    self.right_pane.active_repo_root =
                        super::RightPane::repo_root_of(self.workspace.db_for(repo_root.as_deref()));
                }
                Some(true)
            }
            Event::PreviewFailed { request_id, bookmark_id, repo_root, health } => {
                if *request_id == self.active_preview_request {
                    self.inflight_preview = None;
                    // Live resolution failed; fall back to the persisted snapshot
                    // synchronously (no tree-sitter parse, so it's cheap). The
                    // health was classified on the worker and distinguishes a
                    // missing grammar (No grammar) from query-not-resolving
                    // (Unmatched) and operational failures (Error). Load from the
                    // failed bookmark's owning repo (None → focused repo) under
                    // multi-select.
                    self.right_pane.load_bookmark(
                        self.workspace.db_for(repo_root.as_deref()),
                        bookmark_id,
                        *health,
                    );
                    self.right_pane.finish_loading();
                }
                Some(true)
            }
            Event::StepPreviewReady { request_id, bookmark_id, markdown } => {
                // Apply only if this is still the newest render for the step on
                // screen. The request id rejects an older render of the *same*
                // bookmark that a synchronous re-render (e.g. a `FocusGained`
                // reload) or a newer navigation has since superseded; the
                // bookmark-id check drops a result for a step already paged past.
                if *request_id == self.right_pane.step_preview_request()
                    && self.right_pane.current_step_bookmark_id() == Some(bookmark_id.as_str())
                {
                    self.right_pane.apply_step_markdown((**markdown).clone());
                }
                Some(true)
            }
            Event::FinderIndexed { generation, rows } => {
                self.on_finder_indexed(*generation, rows);
                Some(true)
            }
            Event::FilePreviewReady { request_id, file } => {
                self.on_file_preview_ready(*request_id, file);
                Some(true)
            }
            Event::CollectionStepsResolved { generation, updates } => {
                // Drop a batch for a collection the user has since navigated away
                // from (or reloaded): only the current generation's steps are on
                // screen.
                if *generation == self.right_pane.collection_generation() {
                    self.right_pane.apply_step_live_updates(updates.clone());
                }
                Some(true)
            }
            _ => None,
        }
    }

    /// Build the bookmark-search list rows for a set of bookmarks, formatted to
    /// match the normal bookmark list (symbol summary as emphasis, shortened
    /// path, node icon). Health is seeded from the `live` cache, falling back to
    /// `Unknown` on a miss; callers refresh it via a background live-health task.
    /// Shared by the search-apply and refocus reconcile paths.
    pub(super) fn build_bookmark_search_items(
        hits: &[crate::event::BookmarkHit],
        live: &std::collections::HashMap<String, HealthStatus>,
    ) -> Vec<PanelItem> {
        hits.iter()
            .map(|hit| {
                let bm = &hit.bookmark;
                let summary_info = bm
                    .language
                    .parse::<Language>()
                    .ok()
                    .and_then(|lang| summarizer::summarize_query(&bm.query, Some(lang)).ok());

                // Show the identifier (not the node type) so search results match
                // the formatting of the normal bookmark list, falling back to the
                // deepest node identifier / node-type label rather than the raw
                // query when the target has no `#eq` name.
                let summary = summary_info
                    .as_ref()
                    .map(|s| s.short_display())
                    .unwrap_or_else(|| bm.query.clone());

                let icon = summary_info.as_ref().map(|s| get_node_icon(&s.label)).unwrap_or("");

                let short_path = shorten_path(&bm.file_path, 25);

                // Seed from the live-health cache so a reconcile/refocus rebuild
                // keeps the resolved dot instead of flashing grey; the caller's
                // background task refreshes it if the code has since drifted.
                // Key by the hit's owning repo so two checked repos holding the
                // same id don't cross-contaminate each other's dot.
                let health = live
                    .get(&super::health_key(Some(&hit.repo_root), &bm.id))
                    .copied()
                    .unwrap_or(HealthStatus::Unknown);
                let mut item = PanelItem::new(short_path)
                    .metadata(bm.created_by.clone().unwrap_or_default())
                    .health(health)
                    .icon(icon)
                    .created_at(bm.created_at.clone())
                    .user_data(bm.id.clone())
                    .repo(hit.repo_name.clone(), hit.repo_root.clone());

                // Render the symbol summary as bold emphasis, matching the
                // non-search bookmark list so styling is consistent across both.
                if !summary.is_empty() {
                    item = item.emphasis(summary);
                }

                item
            })
            .collect()
    }

    /// Populate the bookmarks panel from search results.
    ///
    /// Seeds each row's health from the live-health cache for instant rendering
    /// (falling back to `Unknown` on a miss), then spawns a background task to
    /// re-resolve all bookmarks and send `LiveHealthBatch` events that refresh
    /// the dots.
    fn apply_search_results(&mut self, request_id: u64, hits: &[crate::event::BookmarkHit]) {
        // The search finished, so stop the loading spinner.
        self.left_pane.search.set_loading(false);

        // Each hit is tagged with its owning repo, so the builder keys health by
        // that repo's root.
        let items = Self::build_bookmark_search_items(hits, &self.bookmark_live_health);

        // A reconcile re-run refreshes an already-visible narrowed list in place,
        // keeping the user's focus and selection instead of jumping onto the
        // results list and switching tabs like a fresh search does.
        if let Some(idx) = self.take_reconcile_target(request_id) {
            self.apply_reconciled_search_items(idx, items);
            self.update_content_live_preview();
            self.spawn_search_live_health(hits);
            return;
        }

        // Bookmark hits belong in the Bookmarks panel, which is not position 0
        // under a custom tab order.
        let bookmarks_pos = self.tab_position(ContentTab::Bookmarks);
        if let Some(TabContent::List(p)) =
            self.left_pane.content_panel.panels.get_mut(bookmarks_pos)
        {
            p.set_search_items(items);
            p.set_selected(0);
            self.left_pane.content_panel.tabs.set_selected(bookmarks_pos);
        }

        // Move focus off the search bar onto the results list and refresh the
        // preview so it reflects the newly selected result instead of lingering
        // on whatever was previewed before the search ran. Not while bookmark
        // creation mode owns the panes: the results wait, hidden, for browse
        // mode.
        if self.finder.is_none() {
            self.set_focus(FocusArea::ContentPanel);
            self.update_content_live_preview();
        }

        // Spawn background health resolution, grouped by each hit's owning repo.
        self.spawn_search_live_health(hits);
    }

    /// Spawn live-health resolution for a set of search hits, grouped by owning
    /// repo so each batch is tagged with its repo root (matching the
    /// `(repo_root, id)` cache keys). In single-repo mode this is one group over
    /// the focus repo, identical to the pre-fan-out behavior.
    fn spawn_search_live_health(&self, hits: &[crate::event::BookmarkHit]) {
        use std::collections::HashMap;
        let mut by_repo: HashMap<String, Vec<codemark_core::engine::bookmark::Bookmark>> =
            HashMap::new();
        for hit in hits {
            by_repo.entry(hit.repo_root.clone()).or_default().push(hit.bookmark.clone());
        }
        for (root, bookmarks) in by_repo {
            let db_path = self.workspace.db_for(Some(&root)).path().to_path_buf();
            self.spawn_live_health_task_for(Some(root), db_path, bookmarks);
        }
    }

    /// Build the collection-search list rows (name, branch, step count, health)
    /// consistent with the normal collection list. Shared by the search-apply
    /// and refocus reconcile paths.
    pub(super) fn build_collection_search_items(
        hits: &[crate::event::CollectionHit],
        live: &std::collections::HashMap<String, HealthStatus>,
    ) -> Vec<PanelItem> {
        hits.iter()
            .map(|hit| {
                let c = &hit.collection;
                let count = hit.count;
                let health = super::collection_health_status(
                    c.health,
                    live.get(&super::health_key(Some(&hit.repo_root), &c.id)).copied(),
                );
                let branch = c.created_branch.clone().unwrap_or_else(|| "main".to_string());
                let worktrees =
                    super::worktree_cache::for_root(std::path::Path::new(&hit.repo_root));

                PanelItem::new(&c.name)
                    .linked_worktree(super::worktree_cache::in_linked_worktree(&worktrees, c))
                    .secondary_text(&branch)
                    .metadata(format!("{count} steps"))
                    .health(health)
                    .published(c.published_at.is_some())
                    .created_at(c.created_at.clone())
                    .user_data(c.id.clone())
                    .repo(hit.repo_name.clone(), hit.repo_root.clone())
            })
            .collect()
    }

    /// Populate the collections panel from collection search results.
    ///
    /// Mirrors [`Self::apply_search_results`], but targets the Collections tab
    /// and renders collection rows (name, branch, step count, health) consistent
    /// with the normal collection list.
    fn apply_collection_search_results(
        &mut self,
        request_id: u64,
        hits: &[crate::event::CollectionHit],
    ) {
        // The search finished, so stop the loading spinner.
        self.left_pane.search.set_loading(false);

        // Each hit is tagged with its owning repo, so the builder keys health by
        // that repo's root.
        let items = Self::build_collection_search_items(hits, &self.collection_live_health);

        // A reconcile re-run refreshes the Collections panel in place, keeping
        // focus and selection. It applies even when Collections isn't the active
        // tab (the user may have switched away before the terminal refocused),
        // so it must run before the tab-active guard below.
        if let Some(idx) = self.take_reconcile_target(request_id) {
            self.apply_reconciled_search_items(idx, items);
            self.update_content_live_preview();
            return;
        }

        // A semantic collection search runs async; by the time it returns the
        // user may have switched away from the Collections tab. Applying now
        // would yank them back, so discard results unless Collections is still
        // the active Content tab. (request_id only guards superseded searches.)
        if self.active_content_tab() != Some(ContentTab::Collections) {
            return;
        }

        let idx = self.tab_position(ContentTab::Collections);
        if let Some(TabContent::List(p)) = self.left_pane.content_panel.panels.get_mut(idx) {
            p.set_search_items(items);
            p.set_selected(0);
            self.left_pane.content_panel.tabs.set_selected(idx);
        }

        // Move focus off the search bar onto the results list, mirroring the
        // bookmark search path, so arrow keys navigate the collections directly.
        // Not while bookmark creation mode owns the panes (see above).
        if self.finder.is_none() {
            self.set_focus(FocusArea::ContentPanel);
            // Refresh the right-pane overview for the newly selected collection.
            self.update_content_live_preview();
        }
    }

    /// Spawn a background task that resolves the focused repo's bookmarks and
    /// sends `LiveHealthBatch` events, tagged with the focused repo's root, to
    /// update the list health dots progressively. Convenience wrapper for the
    /// callers that operate on a focus-db bookmark subset (search/filter paths);
    /// the merged panel rebuild uses [`Self::spawn_live_health_all_repos`].
    pub(super) fn spawn_live_health_task(
        &self,
        bookmarks: Vec<codemark_core::engine::bookmark::Bookmark>,
    ) {
        self.spawn_live_health_task_for(
            super::db_repo_root(self.db()),
            self.db().path().to_path_buf(),
            bookmarks,
        );
    }

    /// Spawn a live-health pass for *every* checked repo, tagging each batch with
    /// that repo's root so the `(repo_root, id)` cache keys never collide across
    /// repos. In single-repo mode this is exactly one pass over the focus repo,
    /// identical to the pre-multi-repo behavior.
    pub(super) fn spawn_live_health_all_repos(&self) {
        for (root, db) in self.workspace.dbs() {
            let bookmarks = match db
                .list_bookmarks(&codemark_core::engine::bookmark::BookmarkFilter::default())
            {
                Ok(b) => b,
                Err(_) => continue,
            };
            self.spawn_live_health_task_for(
                Some(root.to_string_lossy().to_string()),
                db.path().to_path_buf(),
                bookmarks,
            );
        }
    }

    /// Spawn a background task that resolves `bookmarks` against the db at
    /// `db_path` and sends `LiveHealthBatch` events tagged with `repo_root` to
    /// update the list health dots progressively.
    pub(super) fn spawn_live_health_task_for(
        &self,
        repo_root: Option<String>,
        db_path: std::path::PathBuf,
        bookmarks: Vec<codemark_core::engine::bookmark::Bookmark>,
    ) {
        if bookmarks.is_empty() {
            return;
        }

        let event_handler = self.event_handler.clone();
        // Stamp the current health epoch; results are discarded on apply if the
        // epoch has since advanced (e.g. a grammar refresh on FocusGained).
        let generation = self.health_generation;

        tokio::task::spawn_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            // Each bookmark reads from the worktree of a collection holding it
            // (see `Worktrees::checkout_for_bookmark`), so the list dot agrees
            // with what opening the bookmark shows.
            let worktrees = codemark_core::git::checkout::Worktrees::for_db(&db_path);
            let db = codemark_core::storage::db::Database::open(&db_path).ok();

            // Group bookmarks by (language, file_path) for parse-tree reuse
            use codemark_core::parser::languages::{Language as CL, ParseCache};
            use std::collections::HashMap;

            let mut caches: HashMap<CL, ParseCache> = HashMap::new();
            let mut batch: Vec<(
                String,
                crate::component::HealthStatus,
                codemark_core::git::checkout::Checkout,
            )> = Vec::new();

            // Open a fresh DB connection for the path (only for db_path)
            let db_path_ref = &db_path;

            for bm in &bookmarks {
                let checkout = match &db {
                    Some(db) => worktrees.checkout_for_bookmark(db, bm),
                    None => codemark_core::git::checkout::Checkout::Main,
                };
                let status =
                    (|| -> std::result::Result<LiveUIStatus, codemark_core::error::Error> {
                        // Not being in any checkout outranks a missing grammar.
                        checkout.ensure_present(bm, db_path_ref)?;
                        let language = bm.grammar()?;
                        let cache = match caches.entry(language.clone()) {
                            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                            std::collections::hash_map::Entry::Vacant(e) => {
                                let pc = ParseCache::new(language.clone()).map_err(|err| {
                                    codemark_core::error::Error::TreeSitter(format!(
                                        "failed to create ParseCache for {}: {}",
                                        bm.language, err
                                    ))
                                })?;
                                e.insert(pc)
                            }
                        };

                        let provider = checkout.provider();
                        let result = handle.block_on(
                            codemark_core::engine::resolution::resolve_transient(
                                bm,
                                cache,
                                language,
                                db_path_ref,
                                provider.as_ref(),
                            ),
                        )?;
                        Ok(result.live_status())
                    })();

                // A failure is classified rather than flattened to Broken: a
                // missing grammar means the query never ran, so marking the
                // bookmark broken (red "Unmatched") would make every bookmark
                // in an uninstalled language look rotten.
                let health = match status {
                    Ok(live_status) => crate::component::HealthStatus::from(live_status),
                    Err(e) => crate::component::HealthStatus::from_resolution_error(&e),
                };
                batch.push((bm.id.clone(), health, checkout));

                // Send in batches of 10 for progressive rendering
                if batch.len() >= 10 {
                    let _ = event_handler.send(Event::LiveHealthBatch {
                        generation,
                        repo_root: repo_root.clone(),
                        batch: std::mem::take(&mut batch),
                    });
                }
            }

            // Send remaining items
            if !batch.is_empty() {
                let _ = event_handler.send(Event::LiveHealthBatch { generation, repo_root, batch });
            }
        });
    }

    /// Spawn a background task that live-resolves every collection's bookmarks
    /// and sends [`Event::CollectionHealthBatch`] events carrying each
    /// collection's *worst* live status. This makes collection dots and the
    /// overview label reflect the current on-disk state (the live-preview model)
    /// rather than the persisted snapshot, which goes stale the moment a
    /// bookmark's code drifts.
    ///
    /// A collection is only as healthy as its worst bookmark, so the worst status
    /// across the collection's (non-archived) bookmarks wins. Mirrors
    /// [`spawn_live_health_task`](Self::spawn_live_health_task): reopens the DB by
    /// path, reuses parse caches across collections, and posts in small batches.
    pub(super) fn spawn_collection_health_task(&self) {
        // Fan out per checked repo so each batch is tagged with its own repo
        // root; the `(repo_root, id)` cache keys then never collide across repos.
        // In single-repo mode this is one pass over the focus repo, identical to
        // the pre-multi-repo behavior.
        for (root, db) in self.workspace.dbs() {
            self.spawn_collection_health_task_for(
                Some(root.to_string_lossy().to_string()),
                db.path().to_path_buf(),
            );
        }
    }

    /// Per-repo body of [`Self::spawn_collection_health_task`]: resolve the
    /// collections in the db at `db_path` and send `CollectionHealthBatch` events
    /// tagged with `repo_root`.
    fn spawn_collection_health_task_for(
        &self,
        repo_root: Option<String>,
        db_path: std::path::PathBuf,
    ) {
        use codemark_core::storage::db::Database;

        // Probe on the UI thread so we skip the `spawn_blocking` (which needs a
        // Tokio runtime) entirely when there are no collections — mirroring
        // [`spawn_live_health_task`](Self::spawn_live_health_task)'s empty-set
        // guard, which keeps the unit tests (no runtime) from panicking in
        // `BrowserLayout::new`. Probe the repo's own db (not the focus db) so a
        // repo with collections still spawns even when the focus repo has none.
        let collections = match Database::open(&db_path).and_then(|db| db.list_collections()) {
            Ok(c) if !c.is_empty() => c,
            _ => return,
        };

        let event_handler = self.event_handler.clone();
        let generation = self.health_generation;

        tokio::task::spawn_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            // Listed once per pass; each collection reads from the worktree
            // its branch is checked out in.
            let worktrees = codemark_core::git::checkout::Worktrees::for_db(&db_path);

            let Ok(db) = Database::open(&db_path) else {
                tracing::debug!(
                    target: "codemark::ui",
                    generation,
                    "collection health task: could not open database"
                );
                return;
            };

            use codemark_core::parser::languages::{Language as CL, ParseCache};
            use std::collections::HashMap;
            let mut caches: HashMap<CL, ParseCache> = HashMap::new();
            let mut batch: Vec<(String, Option<HealthStatus>)> = Vec::new();
            let db_path_ref = &db_path;

            for (c, _count) in &collections {
                // `list_bookmarks` does *not* exclude archived bookmarks (unlike
                // `search_bookmarks`), so filter them here to match the persisted
                // aggregation rule (`r.health != 'archived'`). An all-archived
                // collection then has no live bookmarks and emits None.
                // A transient query failure (e.g. a momentary SQLite lock) is
                // retried once so a populated collection's health doesn't linger
                // stale on a hiccup. A *persisting* failure keeps the last-known
                // cached status rather than wiping it to Unknown (which would
                // conflate the error with a genuinely empty/all-archived
                // collection); the next refresh pass corrects it.
                let bookmarks = match db.list_bookmarks_in_collection(&c.id) {
                    Ok(b) => b,
                    Err(_) => {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        match db.list_bookmarks_in_collection(&c.id) {
                            Ok(b) => b,
                            Err(_) => continue,
                        }
                    }
                };

                let checkout = worktrees.checkout_for_collection(c);
                let provider = checkout.provider();
                let mut worst: Option<LiveUIStatus> = None;
                // Whether any step's file is missing from this checkout while
                // the collection's branch has no worktree. See
                // [`collection_health`] for how it combines with `worst`.
                let mut not_checked_out = false;
                for bm in &bookmarks {
                    if bm.health == codemark_core::engine::bookmark::BookmarkHealth::Archived {
                        continue;
                    }
                    let status =
                        (|| -> std::result::Result<LiveUIStatus, codemark_core::error::Error> {
                            checkout.ensure_present(bm, db_path_ref)?;
                            let language = bm.grammar()?;
                            let cache = match caches.entry(language.clone()) {
                                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                                std::collections::hash_map::Entry::Vacant(e) => {
                                    let pc = ParseCache::new(language.clone()).map_err(|err| {
                                        codemark_core::error::Error::TreeSitter(format!(
                                            "failed to create ParseCache for {}: {}",
                                            bm.language, err
                                        ))
                                    })?;
                                    e.insert(pc)
                                }
                            };
                            let result = handle.block_on(
                                codemark_core::engine::resolution::resolve_transient(
                                    bm,
                                    cache,
                                    language,
                                    db_path_ref,
                                    provider.as_ref(),
                                ),
                            )?;
                            Ok(result.live_status())
                        })();
                    let status = match status {
                        Ok(s) => s,
                        Err(codemark_core::error::Error::NotCheckedOut { .. }) => {
                            not_checked_out = true;
                            continue;
                        }
                        Err(_) => LiveUIStatus::Broken,
                    };

                    worst = Some(match worst {
                        None => status,
                        Some(cur) => cur.worst(status),
                    });
                }

                // Emit an entry for *every* collection, including empty ones
                // (worst = None): the handler clears the cache for those so a
                // previously cached status doesn't linger after the collection's
                // bookmarks are removed or archived.
                let health = collection_health(worst, not_checked_out);
                if not_checked_out {
                    tracing::debug!(
                        target: "codemark::git",
                        collection = %c.name,
                        branch = ?checkout.branch(),
                        ?health,
                        "collection has steps missing from this checkout"
                    );
                }
                batch.push((c.id.clone(), health));
                if batch.len() >= 5 {
                    let _ = event_handler.send(Event::CollectionHealthBatch {
                        generation,
                        repo_root: repo_root.clone(),
                        batch: std::mem::take(&mut batch),
                    });
                }
            }

            if !batch.is_empty() {
                let _ = event_handler.send(Event::CollectionHealthBatch {
                    generation,
                    repo_root,
                    batch,
                });
            }

            tracing::debug!(
                target: "codemark::ui",
                generation,
                collection_count = collections.len(),
                "collection health task complete"
            );
        });
    }

    /// Spawn a background task that live-resolves the currently open collection's
    /// steps and streams the results back as [`Event::CollectionStepsResolved`].
    ///
    /// Entering a collection renders every step immediately from cheap persisted
    /// data (see [`RightPane::load_tour_live`]); only the current step is resolved
    /// live on the UI thread. This task performs the expensive per-step work —
    /// tree-sitter resolution + git health projection — off-thread and posts
    /// batches that patch each step's location + health by index, mirroring
    /// [`spawn_live_health_task`](Self::spawn_live_health_task). The captured
    /// `generation` lets the UI drop the batch if the user has since opened a
    /// different collection.
    pub(super) fn spawn_collection_live_resolve(&self) {
        use codemark_core::storage::db::Database;

        let steps = self.right_pane.steps_resolve_input();
        if steps.is_empty() {
            return;
        }
        let generation = self.right_pane.collection_generation();
        // The open collection's own repo, which the checkout belongs to; not
        // necessarily the focused one under multi-repo.
        let db_path =
            self.workspace.db_for(self.right_pane.active_repo_root.as_deref()).path().to_path_buf();
        let event_handler = self.event_handler.clone();
        let checkout = self.right_pane.active_checkout.clone();

        tokio::task::spawn_blocking(move || {
            let Ok(db) = Database::open(&db_path) else {
                return;
            };

            use codemark_core::parser::languages::{Language as CL, ParseCache};
            use std::collections::HashMap;

            let mut caches: HashMap<CL, ParseCache> = HashMap::new();
            let mut batch: Vec<super::StepLiveUpdate> = Vec::new();

            for (index, bm) in &steps {
                // This runs on a spawn_blocking thread, not a runtime worker.
                let update = match super::RightPane::resolve_bookmark_live(
                    bm,
                    &db,
                    &mut caches,
                    false,
                    &checkout,
                ) {
                    Ok(live) => super::StepLiveUpdate {
                        index: *index,
                        file_path: live.abs_path,
                        line_number: live.start_line,
                        line_end: Some(live.end_line),
                        resolved: true,
                        byte_range: Some(live.byte_range),
                        byte_range_source: Some(super::inline_threads::source_hash(&live.source)),
                        health: crate::component::HealthStatus::from(live.status),
                    },
                    Err(e) => {
                        // Live resolution failed; fall back to the persisted
                        // location (the same one the cheap build used).
                        let (file_path, line_number, line_end, _res) =
                            super::RightPane::persisted_step_location(&db, bm, &checkout);
                        let health = crate::component::HealthStatus::from_resolution_error(&e);
                        super::StepLiveUpdate {
                            index: *index,
                            file_path,
                            line_number,
                            line_end,
                            resolved: false,
                            byte_range: None,
                            byte_range_source: None,
                            health,
                        }
                    }
                };
                batch.push(update);

                // Post in small batches so the pager dots + current step correct
                // progressively rather than all at once at the end.
                if batch.len() >= 5 {
                    let _ = event_handler.send(Event::CollectionStepsResolved {
                        generation,
                        updates: std::mem::take(&mut batch),
                    });
                }
            }

            if !batch.is_empty() {
                let _ = event_handler
                    .send(Event::CollectionStepsResolved { generation, updates: batch });
            }
        });
    }

    /// Spawn a background task that resolves a single bookmark preview off the UI
    /// thread (live resolution + file read + markdown render) and sends the
    /// result back as [`Event::PreviewReady`] / [`Event::PreviewFailed`].
    ///
    /// `request_id` is captured from `active_preview_request` so the UI can drop
    /// the result if the selection has since moved on. Mirrors
    /// [`spawn_live_health_task`](Self::spawn_live_health_task) in reopening the DB
    /// by path (since `Database` isn't `Send`), but shares a long-lived
    /// `preview_cache` across tasks so repeat visits to the same file reuse the
    /// parse tree. Debounce serializes these tasks, so the lock is effectively
    /// uncontended.
    pub(super) fn spawn_preview_task(&mut self, bookmark_id: String, repo_root: Option<String>) {
        use codemark_core::storage::db::Database;

        let request_id = self.active_preview_request;
        // Resolve the db from the selected row's repo (None → focused repo) so
        // the preview reads from the right db under multi-select.
        let db_path = self.workspace.db_for(repo_root.as_deref()).path().to_path_buf();
        let head = self.right_pane.head_commit().map(|s| s.to_string());
        let event_handler = self.event_handler.clone();
        let preview_cache = Arc::clone(&self.preview_cache);
        // Chosen here (worktrees are cached on the pane) and recorded so the
        // persisted fallback on `PreviewFailed` and the code pane agree.
        let checkout = {
            let db = self.workspace.db_for(repo_root.as_deref());
            self.right_pane.checkout_for_bookmark(db, &bookmark_id)
        };
        self.right_pane.active_checkout = checkout.clone();

        tokio::task::spawn_blocking(move || {
            let Ok(db) = Database::open(&db_path) else {
                let _ = event_handler.send(Event::PreviewFailed {
                    request_id,
                    bookmark_id,
                    repo_root,
                    health: crate::component::HealthStatus::Unknown,
                });
                return;
            };

            let show_template =
                codemark_core::templates::load_template(codemark_core::templates::SHOW_TEMPLATE);
            let details_template =
                codemark_core::templates::load_template(codemark_core::templates::DETAILS_TEMPLATE);
            let comments_template = codemark_core::templates::load_template(
                codemark_core::templates::COMMENTS_TEMPLATE,
            );

            // Recover from a poisoned lock: a panicked prior task can't corrupt a
            // parse cache in a way that matters (entries are independent), so reuse it.
            let mut cache = preview_cache.lock().unwrap_or_else(|e| e.into_inner());

            // `cache` is a MutexGuard; `&mut cache` derefs to `&mut HashMap`.
            match super::RightPane::build_bookmark_preview(
                &db,
                &bookmark_id,
                &mut cache,
                super::right_pane::PreviewTemplates {
                    show: &show_template,
                    details: &details_template,
                    comments: &comments_template,
                },
                head.as_deref(),
                // This closure runs on a spawn_blocking thread, not a runtime worker.
                false,
                &checkout,
            ) {
                Ok(Some(payload)) => {
                    let _ =
                        event_handler.send(Event::PreviewReady { request_id, repo_root, payload });
                }
                Ok(None) => {
                    let _ = event_handler.send(Event::PreviewFailed {
                        request_id,
                        bookmark_id,
                        repo_root,
                        health: crate::component::HealthStatus::Unknown,
                    });
                }
                Err(e) => {
                    let _ = event_handler.send(Event::PreviewFailed {
                        request_id,
                        bookmark_id,
                        repo_root,
                        health: crate::component::HealthStatus::from_resolution_error(&e),
                    });
                }
            }
        });
    }

    /// Update focus based on mouse click position.
    pub(super) fn handle_mouse_focus(&mut self, event: &Event) {
        if let Event::Mouse(mouse) = event
            && let ratatui::crossterm::event::MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left,
            ) = mouse.kind
        {
            let col = mouse.column;
            let row = mouse.row;

            let search_area = self.left_pane.search_bar().last_area();
            if col >= search_area.x
                && col < search_area.x + search_area.width
                && row >= search_area.y
                && row < search_area.y + search_area.height
            {
                self.set_focus(FocusArea::Search);
            } else {
                let p1_area = self.left_pane.context_panel.last_area();
                if col >= p1_area.x
                    && col < p1_area.x + p1_area.width
                    && row >= p1_area.y
                    && row < p1_area.y + p1_area.height
                {
                    self.set_focus(FocusArea::ContextPanel);
                } else {
                    let p2_area = self.left_pane.filters_panel.last_area();
                    if col >= p2_area.x
                        && col < p2_area.x + p2_area.width
                        && row >= p2_area.y
                        && row < p2_area.y + p2_area.height
                    {
                        self.set_focus(FocusArea::FiltersPanel);
                    } else {
                        let p3_area = self.left_pane.content().last_area();
                        if col >= p3_area.x
                            && col < p3_area.x + p3_area.width
                            && row >= p3_area.y
                            && row < p3_area.y + p3_area.height
                        {
                            self.set_focus(FocusArea::ContentPanel);
                        } else {
                            let right_area = self.right_pane.last_area();
                            if col >= right_area.x
                                && col < right_area.x + right_area.width
                                && row >= right_area.y
                                && row < right_area.y + right_area.height
                            {
                                self.set_focus(FocusArea::Main);
                            }
                        }
                    }
                }
            }
        }
    }

    // ── Key events ───────────────────────────────────────────────────────

    /// Handle keyboard events (focus cycling, shortcuts, actions).
    ///
    /// Returns `Some(true/false)` if handled, `None` to fall through to delegation.
    fn handle_key_event(&mut self, key: &ratatui::crossterm::event::KeyEvent) -> Option<bool> {
        match key.code {
            ratatui::crossterm::event::KeyCode::Enter => {
                return self.handle_enter_key();
            }
            ratatui::crossterm::event::KeyCode::Char(' ') => {
                return self.handle_space_key();
            }
            ratatui::crossterm::event::KeyCode::Tab => {
                if !self.should_handle_keybindings() {
                    return Some(false);
                }
                self.next_focus();
                return Some(true);
            }
            ratatui::crossterm::event::KeyCode::BackTab => {
                if !self.should_handle_keybindings() {
                    return Some(false);
                }
                self.previous_focus();
                return Some(true);
            }
            ratatui::crossterm::event::KeyCode::Esc => {
                if self.focus == FocusArea::Search {
                    self.left_pane.search.clear();
                    // Invalidate every in-flight search, reconcile re-runs
                    // included, so none overwrites the refreshed panels.
                    self.clear_search_requests();
                    self.refresh_all_panels();
                    self.set_focus(FocusArea::ContentPanel);
                    return Some(true);
                }
            }
            // Bookmark creation mode has no Filters panel to jump to.
            ratatui::crossterm::event::KeyCode::Char('2') if self.left_pane.is_creating() => {
                return Some(false);
            }
            ratatui::crossterm::event::KeyCode::Char(c @ '1'..='5')
                if self.should_handle_keybindings() && self.focus != FocusArea::Search =>
            {
                return Some(self.handle_number_key(c));
            }
            // `f` finds a file to bookmark (bookmark creation mode).
            ratatui::crossterm::event::KeyCode::Char('f')
                if key.modifiers.is_empty()
                    && self.should_handle_keybindings()
                    && self.focus != FocusArea::Search
                    && self.finder.is_none() =>
            {
                self.enter_creation_mode();
                return Some(true);
            }
            // `s` jumps focus to the search bar from any other pane. The guard
            // keeps it from firing when search is already focused, so the same
            // key types "s" into the query there.
            ratatui::crossterm::event::KeyCode::Char('s')
                if self.should_handle_keybindings() && self.focus != FocusArea::Search =>
            {
                self.focus = FocusArea::Search;
                self.update_focus_state();
                return Some(true);
            }
            // `S` cycles the sort order of the focused Content list. Only the
            // Bookmarks and Collections tabs support sorting; on any other tab
            // (or pane) it falls through so the key isn't silently swallowed.
            ratatui::crossterm::event::KeyCode::Char('S')
                if self.should_handle_keybindings() && self.focus == FocusArea::ContentPanel =>
            {
                if self.cycle_content_sort() {
                    return Some(true);
                }
            }
            ratatui::crossterm::event::KeyCode::Char('o') => {
                return self.handle_o_key(key);
            }
            ratatui::crossterm::event::KeyCode::Char('d')
                if self.should_handle_keybindings() && self.focus == FocusArea::ContentPanel =>
            {
                return self.handle_delete_key();
            }
            // On the Filters panel's Tags tab: `n` creates a tag, `R` renames
            // the selected one and `d` deletes it.
            ratatui::crossterm::event::KeyCode::Char('n')
                if key.modifiers.is_empty()
                    && self.should_handle_keybindings()
                    && self.tags_tab_focused() =>
            {
                return Some(self.open_tag_create());
            }
            ratatui::crossterm::event::KeyCode::Char('R')
                if self.should_handle_keybindings()
                    && self.tags_tab_focused()
                    && self.open_tag_rename() =>
            {
                return Some(true);
            }
            ratatui::crossterm::event::KeyCode::Char('d')
                if key.modifiers.is_empty()
                    && self.should_handle_keybindings()
                    && self.tags_tab_focused()
                    && self.confirm_delete_tag() =>
            {
                return Some(true);
            }
            // In the code preview, `c` comments on the code under the cursor,
            // `r` replies to the comment the cursor is on and `d` deletes it.
            ratatui::crossterm::event::KeyCode::Char('c')
                if key.modifiers.is_empty()
                    && self.should_handle_keybindings()
                    && self.code_preview_focused() =>
            {
                return Some(self.open_comment_draft());
            }
            ratatui::crossterm::event::KeyCode::Char('r')
                if key.modifiers.is_empty()
                    && self.should_handle_keybindings()
                    && self.comment_thread_focused()
                    && self.open_reply_draft() =>
            {
                return Some(true);
            }
            // `a` on a thread in the code preview sends it to a running agent
            // session (Claude Code through its inbox, or any agent session).
            ratatui::crossterm::event::KeyCode::Char('a')
                if key.modifiers.is_empty()
                    && self.should_handle_keybindings()
                    && self.comment_thread_focused()
                    && self.open_agent_picker() =>
            {
                return Some(true);
            }
            // `E` on a thread in the code preview edits your latest comment
            // in it (`e` is the end-of-word motion there).
            ratatui::crossterm::event::KeyCode::Char('E')
                if self.should_handle_keybindings()
                    && self.comment_thread_focused()
                    && self.open_edit_draft() =>
            {
                return Some(true);
            }
            // `d` on a thread in the code preview asks to delete it.
            ratatui::crossterm::event::KeyCode::Char('d')
                if key.modifiers.is_empty()
                    && self.should_handle_keybindings()
                    && self.comment_thread_focused()
                    && self.confirm_delete_thread() =>
            {
                return Some(true);
            }
            // `c` / `m` copy or move the selected collection to another branch.
            ratatui::crossterm::event::KeyCode::Char('c')
                if key.modifiers.is_empty()
                    && self.should_handle_keybindings()
                    && self.focus == FocusArea::ContentPanel =>
            {
                return self.open_branch_picker(super::TransferKind::Copy);
            }
            ratatui::crossterm::event::KeyCode::Char('m')
                if key.modifiers.is_empty()
                    && self.should_handle_keybindings()
                    && self.focus == FocusArea::ContentPanel =>
            {
                return self.open_branch_picker(super::TransferKind::Move);
            }
            ratatui::crossterm::event::KeyCode::Char('P')
                if self.should_handle_keybindings()
                    && self.focus == FocusArea::ContentPanel
                    // Pushing needs sync credentials; the binding is hidden when
                    // logged out, so treat the key as a no-op to match.
                    && self.logged_in =>
            {
                if let Some(ContentTab::Collections) = self.active_content_tab() {
                    self.start_push_collection();
                    return Some(true);
                }
            }
            ratatui::crossterm::event::KeyCode::Char('p')
                if self.should_handle_keybindings() && self.focus == FocusArea::ContentPanel =>
            {
                return self.handle_pull_key();
            }
            ratatui::crossterm::event::KeyCode::Char('H')
                if self.should_handle_keybindings()
                    && (self.focus == FocusArea::ContentPanel || self.focus == FocusArea::Main) =>
            {
                self.start_heal_selection();
                return Some(true);
            }
            ratatui::crossterm::event::KeyCode::Char('J')
                if self.should_handle_keybindings() && self.focus != FocusArea::Search =>
            {
                // Scroll the visible preview regardless of which pane has focus;
                // capital J/K are reserved for this so they never collide with
                // the lowercase j/k list navigation.
                return Some(self.right_pane.scroll_main_content(super::PREVIEW_SCROLL_LINES));
            }
            ratatui::crossterm::event::KeyCode::Char('K')
                if self.should_handle_keybindings() && self.focus != FocusArea::Search =>
            {
                return Some(self.right_pane.scroll_main_content(-super::PREVIEW_SCROLL_LINES));
            }
            ratatui::crossterm::event::KeyCode::Char('+')
            | ratatui::crossterm::event::KeyCode::Char('=')
                if self.should_handle_keybindings() && self.focus.is_resizable() =>
            {
                return Some(self.handle_resize(true));
            }
            ratatui::crossterm::event::KeyCode::Char('_')
            | ratatui::crossterm::event::KeyCode::Char('-')
                if self.should_handle_keybindings() && self.focus.is_resizable() =>
            {
                return Some(self.handle_resize(false));
            }
            _ => {}
        }
        None
    }

    /// Handle Enter key — activate/open the selected item in the focused panel.
    fn handle_enter_key(&mut self) -> Option<bool> {
        if self.focus == FocusArea::Search {
            // Show the loading spinner while the search runs (semantic search in
            // particular is slow). It is cleared when results or an error arrive.
            if !self.left_pane.search.query().is_empty() {
                self.left_pane.search.set_loading(true);
            }
            self.execute_search();
            return Some(true);
        }
        if self.focus == FocusArea::ContextPanel {
            return Some(self.activate_context_selection(true));
        }
        if self.focus == FocusArea::FiltersPanel
            && let Some(panel) = self.left_pane.filters_panel.active_panel_mut()
        {
            panel.activate_selected();
            self.update_tours_collections();
            return Some(true);
        }
        if self.focus == FocusArea::ContentPanel {
            return self.activate_content_selection();
        }
        None
    }

    /// Handle Space key — activate/toggle without moving focus away.
    fn handle_space_key(&mut self) -> Option<bool> {
        if self.focus == FocusArea::ContextPanel {
            return Some(self.activate_context_selection(false));
        }
        if self.focus == FocusArea::FiltersPanel
            && let Some(panel) = self.left_pane.filters_panel.active_panel_mut()
        {
            panel.activate_selected();
            self.update_tours_collections();
            return Some(true);
        }
        if self.focus == FocusArea::ContentPanel {
            return self.activate_content_selection();
        }
        None
    }

    /// Activate the currently selected item in Context panel (Repos, Owners, or Auth).
    ///
    /// `single_select` distinguishes the two activation keys on the Repos tab:
    /// - Enter (`true`) selects that repo exclusively — it becomes the sole
    ///   checked repo — and moves focus to the Content panel.
    /// - Space (`false`) toggles the repo in/out of the multi-repo scope and
    ///   keeps focus on the Context panel.
    fn activate_context_selection(&mut self, single_select: bool) -> bool {
        let active_tab = ContextTab::from_index(self.left_pane.context_panel.tabs.selected_index());
        match active_tab {
            Some(ContextTab::Owners) => {
                // Owners tab: toggle owner selection and filter repos
                if let Some(panel) = self.left_pane.context_panel.active_panel_mut() {
                    panel.activate_selected();
                }
                self.update_repos_by_owner();
                return true;
            }
            Some(ContextTab::Auth) => {
                // Auth tab is read-only; nothing to activate.
                return false;
            }
            _ => {}
        }
        // Repos tab: the two activation keys diverge here.
        //
        // Space (`single_select == false`) is multi-select — toggling a repo
        // adds/removes it from the query scope (`RepoWorkspace::set_scope`),
        // which the merged panels then span. The last checked repo can't be
        // unchecked (the scope never empties and the panel never shows zero
        // checkmarks).
        //
        // Enter (`single_select == true`) is single-select — the selected repo
        // becomes the sole checked one, replacing whatever scope was set, and
        // focus moves to the Content panel.
        if let Some(panel) = self.left_pane.context_panel.active_panel_mut()
            && let Some(selected) = panel.selected()
            && let Some(root) = selected.user_data.as_ref()
        {
            // Owned copy of the activated repo's root before mutating the panel.
            let toggled_root = root.clone();

            if single_select {
                panel.activate_selected_exclusive();
            } else {
                panel.activate_selected();

                // Uncheck-last guard: if toggling off left zero checkmarks,
                // revert it so at least one repo stays checked, then bail without
                // touching scope. `set_scope` already no-ops on empty, but the
                // panel must not display zero checkmarks either.
                if panel.active_items().is_empty() {
                    panel.activate_selected();
                    return true;
                }
            }

            // Collect all checked repo roots (owned) before the &mut self calls.
            let checked_roots: Vec<std::path::PathBuf> =
                panel.active_items().into_iter().map(std::path::PathBuf::from).collect();
            // Was the activated repo just checked (in scope) or unchecked?
            let toggled_in_scope =
                checked_roots.iter().any(|r| r.as_os_str() == toggled_root.as_str());

            let _ = self.workspace.set_scope(&checked_roots);
            // If the activated repo is now checked, focus it. If the user just
            // UNchecked the selected repo, leave focus to set_scope's fallback.
            if toggled_in_scope {
                self.workspace.set_focus(std::path::PathBuf::from(&toggled_root));
            }
            self.after_scope_change();
            if single_select {
                self.set_focus(FocusArea::ContentPanel);
            }
            return true;
        }
        false
    }

    /// Activate the currently selected item in Content panel (Bookmarks, Tours, Collections).
    pub(super) fn activate_content_selection(&mut self) -> Option<bool> {
        match self.active_content_tab() {
            Some(ContentTab::Tours) => {
                if let Some(panel) = self.left_pane.content_panel.active_panel_mut()
                    && let Some(selected) = panel.selected()
                {
                    if let Some(ref ud) = selected.user_data
                        && let Some(remote_id) = ud.strip_prefix("remote:")
                    {
                        let remote_id = remote_id.to_string();
                        self.start_pull_tour(remote_id);
                        return Some(true);
                    }
                    // Capture the owning repo (owned) before dropping the panel
                    // borrow so the preview loads from the selected row's repo.
                    let repo_root = selected.repo_root().map(str::to_string);
                    let tour_name = selected.text().to_string();
                    panel.activate_selected();
                    self.right_pane.load_tour_live(
                        self.workspace.db_for(repo_root.as_deref()),
                        &tour_name,
                        &mut self.session_cache,
                    );
                    // Only the first step was resolved live; resolve the rest off
                    // the UI thread so entering the tour stays snappy.
                    self.spawn_collection_live_resolve();
                    // Enter opens the item in the preview: focus it, not
                    // whichever right-pane section (e.g. Details) was last used.
                    self.right_pane.focus_steps();
                    self.set_focus(FocusArea::Main);
                    return Some(true);
                }
            }
            Some(ContentTab::Collections) => {
                if let Some(panel) = self.left_pane.content_panel.active_panel_mut()
                    && let Some(selected) = panel.selected()
                {
                    // Capture the owning repo (owned) before dropping the panel
                    // borrow so the preview loads from the selected row's repo.
                    let repo_root = selected.repo_root().map(str::to_string);
                    let tour_name = selected.text().to_string();
                    panel.activate_selected();
                    self.right_pane.load_tour_live(
                        self.workspace.db_for(repo_root.as_deref()),
                        &tour_name,
                        &mut self.session_cache,
                    );
                    // Only the first step was resolved live; resolve the rest off
                    // the UI thread so entering the collection stays snappy.
                    self.spawn_collection_live_resolve();
                    // Enter opens the item in the preview: focus it, not
                    // whichever right-pane section (e.g. Details) was last used.
                    self.right_pane.focus_steps();
                    self.set_focus(FocusArea::Main);
                    return Some(true);
                }
            }
            Some(ContentTab::Bookmarks) => {
                if let Some(panel) = self.left_pane.content_panel.active_panel_mut()
                    && let Some(selected) = panel.selected()
                    && let Some(id) = selected.user_data.clone()
                {
                    let repo_root = selected.repo_root().map(str::to_string);
                    panel.activate_selected();
                    self.right_pane.load_bookmark_live(
                        self.workspace.db_for(repo_root.as_deref()),
                        &id,
                        &mut self.session_cache,
                    );
                    // Enter opens the item in the preview: focus it, not
                    // whichever right-pane section (e.g. Details) was last used.
                    self.right_pane.focus_steps();
                    self.set_focus(FocusArea::Main);
                    return Some(true);
                }
            }
            None => {}
        }
        None
    }

    /// Cycle the sort order of the active Content list (Bookmarks or Collections).
    ///
    /// Returns `false` on tabs that don't support sorting (e.g. Tours) so the
    /// caller can let the key fall through. On success the right-pane preview is
    /// refreshed since the selection may now point at a different item.
    fn cycle_content_sort(&mut self) -> bool {
        let tab = self.active_content_tab();
        if !matches!(tab, Some(ContentTab::Bookmarks) | Some(ContentTab::Collections)) {
            return false;
        }
        let Some(panel) = self.left_pane.content_panel.active_panel_mut() else {
            return false;
        };
        let method = panel.cycle_sort();
        tracing::debug!(target: "codemark::ui", ?tab, ?method, "content sort cycled");
        // The selection kept its item but its row (and neighbors) moved; refresh
        // the preview so it matches whatever is now selected. Cancel any pending/
        // in-flight resolve first so a stale async result can't land on top of the
        // synchronous render below.
        self.cancel_inflight_preview();
        self.update_content_live_preview();
        true
    }

    /// Handle number keys 1-6 for direct focus switching.
    fn handle_number_key(&mut self, c: char) -> bool {
        // Numbers jump to the visible panes 1..=5, matching the `[N]` badge on
        // each pane's border. The search bar is excluded — it has its own `s`
        // shortcut — so the numbering starts at Context panel.
        match c {
            '1' => {
                self.focus = FocusArea::ContextPanel;
                self.update_focus_state();
            }
            '2' => {
                self.focus = FocusArea::FiltersPanel;
                self.update_focus_state();
            }
            '3' => {
                self.focus = FocusArea::ContentPanel;
                self.update_focus_state();
            }
            '4' => {
                self.focus = FocusArea::Main;
                self.right_pane.focus_steps();
                self.update_focus_state();
            }
            '5' => {
                self.focus = FocusArea::Main;
                self.right_pane.focus_details();
                self.update_focus_state();
            }
            _ => return false,
        }
        true
    }

    /// Handle 'o' key — open in editor (plain) or copy ID/markdown (Ctrl+O).
    fn handle_o_key(&mut self, key: &ratatui::crossterm::event::KeyEvent) -> Option<bool> {
        let ctrl = key.modifiers.contains(ratatui::crossterm::event::KeyModifiers::CONTROL);

        if !ctrl {
            if self.should_handle_keybindings() && self.focus != FocusArea::Search {
                self.open_in_editor();
                return Some(true);
            }
            return None;
        }

        // Ctrl+O: copy ID or markdown depending on focus
        if !self.should_handle_keybindings() {
            return None;
        }

        if self.focus == FocusArea::ContentPanel {
            match self.active_content_tab() {
                Some(ContentTab::Bookmarks) | Some(ContentTab::Collections) => {
                    if let Some(panel) = self.left_pane.content_panel.active_panel_mut()
                        && let Some(selected) = panel.selected()
                        && let Some(id) = selected.user_data.clone()
                    {
                        self.copy_and_notify(&id, Some(format!("Copied ID: {id}")));
                    } else {
                        self.pending_notification = Some(HealNotification {
                            message: "No item selected".to_string(),
                            success: false,
                        });
                    }
                }
                _ => {}
            }
            return Some(true);
        }

        if self.focus == FocusArea::Main {
            if let Some(markdown) = self.right_pane.active_markdown_content().map(|m| m.to_owned())
            {
                self.copy_and_notify(&markdown, Some("Copied markdown content".to_string()));
            } else {
                self.pending_notification = Some(HealNotification {
                    message: "No markdown content to copy".to_string(),
                    success: false,
                });
            }
            return Some(true);
        }

        None
    }

    /// Handle 'd' key — confirm deletion of the selected collection or bookmark.
    ///
    /// This opens a modal confirmation dialog; the actual deletion happens only
    /// once the user confirms (see [`BrowserLayout::handle_dialog_key`]).
    fn handle_delete_key(&mut self) -> Option<bool> {
        match self.active_content_tab() {
            Some(ContentTab::Collections) => {
                // Extract the selected row's name + owning repo up front, then drop
                // the panel borrow so the db lookups below can borrow `self`.
                let selection = self
                    .left_pane
                    .content_panel
                    .active_panel()
                    .and_then(|panel| panel.selected())
                    .map(|selected| {
                        (selected.text().to_string(), selected.repo_root().map(str::to_string))
                    });
                if let Some((collection_name, repo_root)) = selection {
                    // Route the lookup/count to the selected row's repo (None →
                    // focused repo). Resolve the collection + exclusive bookmark
                    // count while the `db` borrow is live, capturing owned values so
                    // no db borrow crosses the `&mut self` calls below.
                    let db = self.workspace.db_for(repo_root.as_deref());
                    let Ok(Some(collection)) = db.get_collection_by_name(&collection_name) else {
                        return None;
                    };
                    // Deleting a collection also deletes its bookmarks — they're
                    // almost always created alongside the collection. Bookmarks
                    // shared with another collection are preserved, so only count
                    // the ones that will actually be removed.
                    //
                    // Surface a count failure rather than defaulting to 0, which
                    // would open a destructive confirmation that understates what's
                    // about to be deleted.
                    let bm_count = match db.count_exclusive_collection_bookmarks(&collection.id) {
                        Ok(count) => count,
                        Err(err) => {
                            tracing::warn!(
                                target: "codemark::ui",
                                error = %err,
                                "failed to count collection bookmarks before delete"
                            );
                            self.pending_notification = Some(HealNotification {
                                message: format!("Couldn't count bookmarks: {err}"),
                                success: false,
                            });
                            return Some(true);
                        }
                    };
                    let collection_id = collection.id;
                    let bookmarks_line = match bm_count {
                        0 => String::new(),
                        1 => "\n1 bookmark will be deleted.".to_string(),
                        n => format!("\n{n} bookmarks will be deleted."),
                    };
                    // Delete by the stable id; names are not uniquely constrained.
                    self.request_confirmation(ConfirmDialog::new(
                        "Delete Collection",
                        format!("Delete collection \"{collection_name}\"?{bookmarks_line}"),
                        DialogAction::DeleteCollection { id: collection_id, repo_root },
                    ));
                    return Some(true);
                }
            }
            Some(ContentTab::Bookmarks) => {
                if let Some(panel) = self.left_pane.content_panel.active_panel_mut()
                    && let Some(selected) = panel.selected()
                    && let Some(id) = selected.user_data.clone()
                {
                    let label = selected.text().to_string();
                    // Route the delete to the selected row's repo (None → focused).
                    let repo_root = selected.repo_root().map(str::to_string);
                    self.request_confirmation(ConfirmDialog::new(
                        "Delete Bookmark",
                        format!("Delete bookmark \"{}\"?", label),
                        DialogAction::DeleteBookmark { id, repo_root },
                    ));
                    return Some(true);
                }
            }
            _ => {}
        }
        None
    }

    /// Handle 'p' key — pull a remote tour or refresh the remote listing.
    fn handle_pull_key(&mut self) -> Option<bool> {
        if let Some(ContentTab::Tours) = self.active_content_tab() {
            let should_pull = self
                .left_pane
                .content_panel
                .active_panel_mut()
                .and_then(|panel| panel.selected())
                .and_then(|selected| {
                    selected
                        .user_data
                        .as_ref()
                        .and_then(|ud| ud.strip_prefix("remote:").map(|id| id.to_string()))
                });

            if let Some(remote_id) = should_pull {
                self.start_pull_tour(remote_id);
            } else {
                self.fetch_remote_tours();
            }
            return Some(true);
        }
        None
    }

    /// Handle +/= or -/_ keys for resizing panes.
    fn handle_resize(&mut self, grow: bool) -> bool {
        if self.focus == FocusArea::Main {
            // Beside the preview, the details pane is part of the preview's
            // layout, so `+`/`-` keep cycling that layout from either side.
            // The portrait layout never puts the comments beside the code.
            let portrait = self.is_portrait();
            let current = self.right_pane_size.effective(portrait);
            if self.right_pane.focused == RightPaneFocus::Details && !current.details_beside() {
                // Cycle details pane size (Regular → Half → Full)
                let old_size = self.details_pane_size;
                self.details_pane_size = if grow {
                    self.details_pane_size.increase()
                } else {
                    self.details_pane_size.decrease()
                };
                // Reset steps fullscreen to avoid conflicting states
                self.right_pane_size = RightPaneSize::Regular;
                tracing::debug!(
                    target: "codemark::ui",
                    ?old_size,
                    new_size = ?self.details_pane_size,
                    grow,
                    "details pane resized"
                );
            } else {
                // Cycle the preview pane layout
                // (Regular → Full → SideComments → PreviewOnly → Regular),
                // skipping SideComments in the portrait layout.
                let next = current.cycle(grow, portrait);
                // Entering the side-by-side layout shows the comment list.
                if next.details_beside() && !current.details_beside() {
                    self.right_pane.show_details_tab();
                }
                self.right_pane_size = next;
                // Reset details fullscreen to avoid conflicting states
                self.details_pane_size = DetailsPaneSize::Regular;
                // Keep focus on the side panel when it stays visible beside
                // the preview; otherwise the preview takes it.
                if next.is_fullscreen()
                    && !(next.details_beside()
                        && self.right_pane.focused == RightPaneFocus::Details)
                {
                    self.right_pane.focus_steps();
                }
                tracing::debug!(
                    target: "codemark::ui",
                    ?next,
                    "preview pane layout cycled"
                );
            }
        } else if grow {
            self.left_pane_size = self.left_pane_size.increase();
            self.left_pane.set_resize_mode(self.left_pane_size);
            self.left_pane.set_focused_area(self.focus);
        } else {
            self.left_pane_size = self.left_pane_size.decrease();
            self.left_pane.set_resize_mode(self.left_pane_size);
            self.left_pane.set_focused_area(self.focus);
        }
        true
    }

    // ── Delegation to child components ───────────────────────────────────

    /// Delegate events to the appropriate child pane/component.
    fn handle_delegation(&mut self, event: &Event) -> bool {
        match event {
            Event::Mouse(_) => {
                let old_tab = self.left_pane.content_panel.tabs.selected_index();

                let left_handled = self.left_pane.handle_event(event);
                let right_handled = self.right_pane.handle_event(event);
                self.debounce_step_preview();
                // A click on a `codemark://` link navigates inside the TUI.
                let followed = self.follow_pending_route();
                let handled = left_handled || right_handled || followed;

                let new_tab = self.left_pane.content_panel.tabs.selected_index();
                if new_tab != old_tab {
                    self.refresh_tags();
                    self.sync_steps_tab_label();
                    if self.tab_order.tab_at(new_tab) == Some(ContentTab::Tours) {
                        self.fetch_remote_tours();
                    }
                    // Refresh the preview for the newly active tab so it doesn't
                    // linger on content from the previous tab. Bookmarks resolve
                    // in the background so a slow live resolve (e.g. under CPU
                    // contention from a concurrent semantic search) can't freeze
                    // the switch.
                    self.preview_after_tab_change();
                }

                // A click on the sort glyph reordered the list; refresh the
                // preview so it tracks the (re-positioned) selection, matching
                // the `S` shortcut path. Cancel any pending/in-flight resolve
                // first so a stale async result can't overwrite the synchronous
                // render.
                if self.left_pane.content_panel.take_sort_changed() {
                    self.cancel_inflight_preview();
                    self.update_content_live_preview();
                }

                if self.focus == FocusArea::ContentPanel
                    && let Some(id) = self.left_pane.content_panel.take_selection_change()
                    && let Some(tab) = self.tab_order.tab_at(new_tab)
                {
                    self.on_content_selection_changed(tab, &id);
                }
                handled
            }
            Event::Key(_key) => {
                if !self.should_handle_keybindings() {
                    return false;
                }

                let old_tab = self.left_pane.content_panel.tabs.selected_index();
                let handled = match self.focus {
                    FocusArea::Search => self.left_pane.search.handle_event(event),
                    FocusArea::ContextPanel => self.left_pane.context_panel.handle_event(event),
                    FocusArea::FiltersPanel => self.left_pane.filters_panel.handle_event(event),
                    FocusArea::ContentPanel => {
                        let handled = self.left_pane.content_panel.handle_event(event);
                        if let Some(id) = self.left_pane.content_panel.take_selection_change()
                            && let Some(tab) = self.active_content_tab()
                        {
                            self.on_content_selection_changed(tab, &id);
                        }
                        handled
                    }
                    FocusArea::Main => {
                        let handled = self.right_pane.handle_event(event);
                        self.debounce_step_preview();
                        // `Enter` on a `codemark://` link navigates inside the TUI.
                        self.follow_pending_route() || handled
                    }
                    // Unreachable: should_handle_keybindings() returns false in
                    // filter mode, so the early return on line 668 fires first.
                    FocusArea::Filter => unreachable!(),
                };

                let new_tab = self.left_pane.content_panel.tabs.selected_index();
                if new_tab != old_tab {
                    self.refresh_tags();
                    self.sync_steps_tab_label();
                    if self.tab_order.tab_at(new_tab) == Some(ContentTab::Tours) {
                        self.fetch_remote_tours();
                    }
                    // Refresh the preview for the newly active tab so it doesn't
                    // linger on content from the previous tab. Bookmarks resolve
                    // in the background so a slow live resolve (e.g. under CPU
                    // contention from a concurrent semantic search) can't freeze
                    // the switch.
                    self.preview_after_tab_change();
                }

                handled
            }
            _ => false,
        }
    }
}

/// A collection's health from its live-resolved steps.
///
/// `worst` is the worst status among the steps that resolved, and
/// `not_checked_out` says whether any step's file was missing while the
/// collection's branch has no worktree.
///
/// The collection is only "Not checked out" when *no* step resolved: then the
/// branch really isn't here. When some steps resolve, the collection's code is
/// in this checkout (often the branch was merged) and the missing files were
/// deleted or moved since, so those steps count as `Broken` (what a persisted
/// `stale` collection shows) instead of striking out the whole collection.
fn collection_health(worst: Option<LiveUIStatus>, not_checked_out: bool) -> Option<HealthStatus> {
    match (worst, not_checked_out) {
        (None, true) => Some(HealthStatus::NotCheckedOut),
        (Some(w), true) => Some(HealthStatus::from(w.worst(LiveUIStatus::Broken))),
        (w, false) => w.map(HealthStatus::from),
    }
}

#[cfg(test)]
mod collection_health_tests {
    use super::*;

    #[test]
    fn every_step_missing_is_not_checked_out() {
        assert_eq!(collection_health(None, true), Some(HealthStatus::NotCheckedOut));
    }

    #[test]
    fn some_steps_resolving_marks_the_missing_ones_broken_not_the_collection_not_checked_out() {
        assert_eq!(
            collection_health(Some(LiveUIStatus::Healthy), true),
            Some(HealthStatus::Broken)
        );
        assert_eq!(
            collection_health(Some(LiveUIStatus::Drifted), true),
            Some(HealthStatus::Broken)
        );
    }

    #[test]
    fn nothing_missing_is_the_worst_resolved_status() {
        assert_eq!(
            collection_health(Some(LiveUIStatus::Healthy), false),
            Some(HealthStatus::Healthy)
        );
        assert_eq!(
            collection_health(Some(LiveUIStatus::Drifted), false),
            Some(HealthStatus::Drifted)
        );
        assert_eq!(collection_health(None, false), None);
    }
}
