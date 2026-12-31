//! Browser layout for the Codemark TUI.
//!
//! This module provides the main browser layout with a left sidebar
//! containing search, repos, and tours, and a right main content area.

mod agent_picker;
mod bindings;
mod collection_picker;
mod comment_draft;
mod config_info;
mod data;
mod dialog;
mod events;
mod file_finder;
mod inline_threads;
mod left_pane;
mod mention_complete;
mod navigate;
mod right_pane;
mod search;
mod tabbed_panel;
pub(crate) mod tabs;
mod tag_manager;
mod text_area;
mod transfer;
mod types;
mod workspace;
pub(crate) mod worktree_cache;

pub use file_finder::{FileContent, FinderFile, FinderRow, GrammarStatus};
pub use left_pane::{LeftMode, LeftPane};
pub use right_pane::{RightPane, RightPaneFocus};
pub use search::{SearchBar, SearchMode};
pub use tabbed_panel::{TabbedPanel, bookmark_to_panel_item};
pub use tabs::{ContentTab, ContentTabOrder, ContextTab, FiltersTab, Tab, TabSelection};
pub use tag_manager::{TagInput, TagInputKind};
pub use transfer::{BranchPicker, TransferKind, TransferPlanned};
pub use types::{
    ConfirmDialog, DetailsPaneSize, DialogAction, DialogButton, ExternalCommand, FocusArea,
    HealNotification, HealTarget, LayoutMode, LeftPaneSize, PreviewPayload, RightPaneSize,
    SectionConfig, SpinningItem, StepData, StepLiveUpdate, StepPreviewMarkdown, TabContent,
    escape_markdown,
};
pub use workspace::RepoWorkspace;

use crate::component::{Component, HealthStatus, PanelItem};
use crate::event::Event;
use codemark_core::config::Config;
#[cfg(feature = "semantic")]
use codemark_core::embeddings::config::EmbeddingModel;
use codemark_core::engine::bookmark::{Bookmark, BookmarkFilter};
use codemark_core::parser::languages::{Language as CodemarkLanguage, ParseCache};
#[cfg(feature = "semantic")]
use codemark_core::storage::SemanticRepo;
use codemark_core::storage::db::Database;
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Start of the request IDs used by background search reconciles; user
/// searches count up from 0 and never get here.
const RECONCILE_REQUEST_BASE: u64 = 1 << 63;

/// Number of ticks (tick rate ≈ 100ms) to wait after the last Content panel selection
/// change before spawning the background preview resolve. Coalesces fast
/// scrolling so only the item the user lands on is resolved.
const PREVIEW_DEBOUNCE_TICKS: usize = 1;

/// Ticks of no pager movement that mark a step move as "settled". A move after
/// this much quiet is a discrete press and renders immediately; while a held
/// key repeats, moves land within this window every tick, so the (synchronous)
/// step render is deferred until a quiet window follows the last move. Must be
/// ≥ 2: a hold produces a move every tick, i.e. a one-tick gap, which must not
/// count as settled.
const STEP_MOVE_SETTLE_TICKS: usize = 2;

/// Number of ticks a preview may stay in flight before the loading indicator is
/// shown. Fast/cached resolves complete (and the result event is applied) within
/// this window, so the previous preview stays put and no spinner flashes; only a
/// genuinely slow resolve reveals the indicator.
const PREVIEW_LOADING_GRACE_TICKS: usize = 2;

/// Number of lines the preview scrolls per `J`/`K` press. These keys scroll the
/// visible preview from any focus, so they step a few lines at a time for quick
/// reading without overshooting.
const PREVIEW_SCROLL_LINES: i32 = 5;

/// Shorten a file path to fit within a maximum width, prioritizing the last path components.
///
/// If the path exceeds `max_width`, it will be truncated to show the last components
/// with a "../" prefix. For example, "/very/long/path/to/file.rs" with max_width=25
/// might become "../path/to/file.rs".
fn shorten_path(path: &str, max_width: usize) -> String {
    if path.len() <= max_width {
        return path.to_string();
    }

    // Try to find a good breaking point by working backwards from the end
    let components: Vec<&str> = path.split('/').collect();
    let mut result = String::new();
    let prefix_overhead = 3; // "../" prefix that will be added if we truncate

    // Start from the last component and work backwards
    for (_i, component) in components.iter().enumerate().rev() {
        let component_len = component.len();
        let separator_len = if result.is_empty() { 0 } else { 1 }; // '/' separator

        // Use max_width - prefix_overhead unconditionally to avoid edge cases
        // where we build a string that then exceeds max_width after prepending "../"
        let budget = max_width.saturating_sub(prefix_overhead);
        if result.len() + component_len + separator_len > budget {
            // Stop here and add "../" prefix if we have any components
            if !result.is_empty() {
                result = format!("../{}", result);
            }
            break;
        }

        // Add this component
        if result.is_empty() {
            result = component.to_string();
        } else {
            result = format!("{}/{}", component, result);
        }
    }

    // Fallback: if we couldn't build anything meaningful, just truncate with ellipsis
    // Use char_indices() for UTF-8 safety
    if result.is_empty() || result.len() > max_width {
        if path.len() > max_width {
            let take = max_width.saturating_sub(3);
            let start =
                path.char_indices().rev().nth(take.saturating_sub(1)).map(|(i, _)| i).unwrap_or(0);
            format!("...{}", &path[start..])
        } else {
            path.to_string()
        }
    } else {
        result
    }
}

/// The main browser layout.
///
/// Splits the screen vertically with a left sidebar (40%) and right main area (60%).
/// Each section has numbered tabs that can be cycled with `[` and `]`.
pub struct BrowserLayout {
    /// Open database connections for the checked repos, with a focused repo that
    /// single-repo operations act on via [`BrowserLayout::db`].
    workspace: RepoWorkspace,
    /// Global repository registry
    registry: rusqlite::Connection,
    /// Left sidebar components
    left_pane: LeftPane,
    /// Right main content area
    right_pane: RightPane,
    /// Display order of the Content panel tabs, from `[tui].content_tab_order`. Maps
    /// on-screen tab positions to [`ContentTab`] identities; fixed for the
    /// session so panel positions stay valid for in-flight requests.
    tab_order: ContentTabOrder,
    /// Current focus area
    focus: FocusArea,
    /// Previous focus area before entering filter mode
    previous_focus: Option<FocusArea>,
    /// Bookmark creation mode's state, while it is on (see `file_finder`).
    finder: Option<file_finder::FinderState>,
    /// Last id handed to a finder listing or preview read.
    finder_seq: u64,
    /// The directory the TUI was started in: the finder reads each repo's
    /// files from the checkout this is in, when it is one of the repo's (see
    /// `codemark_core::git::files::checkout_root`).
    launch_dir: Option<std::path::PathBuf>,
    /// The grammar registry client, for naming the grammar a file needs from
    /// the cached index. `None` until the event loop provides one.
    registry_client: Option<codemark_core::grammar::registry_source::RegistryClient>,
    /// The left column's last focused list panel, which `←` returns to from
    /// the right column (the right pane remembers its own section).
    last_left_focus: FocusArea,
    /// Pending external command to be executed
    pending_command: Option<ExternalCommand>,
    /// Pending heal notification to be displayed
    pending_notification: Option<HealNotification>,
    /// Event handler for sending custom events
    event_handler: crate::event::EventHandler,
    /// Clipboard for copy operations (keeps the native context alive for X11
    /// selection ownership; falls back to OSC 52).
    clipboard: crate::clipboard::Clipboard,
    /// Current size mode for the left pane
    left_pane_size: LeftPaneSize,
    /// Current size mode for the right pane (preview)
    right_pane_size: RightPaneSize,
    /// Current size mode for the details pane
    details_pane_size: DetailsPaneSize,
    /// Column arrangement from `[tui].layout`; resolved against the frame
    /// size on every render (see [`LayoutMode::is_portrait`]).
    layout_mode: LayoutMode,
    /// Whether the last frame stacked both columns into one (portrait with
    /// both visible), where Tab walks every section linearly. Set by render.
    stacked: std::cell::Cell<bool>,
    /// Whether the last frame used the single-column (portrait) layout, so
    /// overlays drawn over the browser can size themselves to match.
    portrait: std::cell::Cell<bool>,
    /// The Content selection the preview was last loaded for, so the stacked
    /// Tab cycle re-previews the list only when its selection has changed.
    previewed_selection: Option<(ContentTab, String)>,
    /// Whether a tour pull is in progress (for post-pull panel rebuild)
    is_pulling_tour: bool,
    /// Remote tour ids with a pull task currently in flight. The dedup guard for
    /// [`start_pull_tour`](Self::start_pull_tour) reads this instead of the
    /// spinner list, which the global cleanup can drain while an overlapping
    /// pull is still running. An id is released by [`Event::TourPullFinished`].
    pulling_tour_ids: std::collections::HashSet<String>,
    /// Panel items currently showing an animated spinner
    spinning_items: Vec<SpinningItem>,
    /// Tick at which spinners should be cleared (deferred to complete at least one full cycle)
    spinner_clear_at: Option<usize>,
    /// Tick counter for spinner animation
    tick_count: usize,
    /// `(PRAGMA data_version, content_version)` last seen for each open
    /// database, keyed by its path. A content change means another process
    /// (the CLI, an agent's skill) wrote something the panels show, so they
    /// are rebuilt (see `poll_external_writes`).
    db_versions: HashMap<std::path::PathBuf, events::ChangeMarkers>,
    /// When the most recent external write not yet reloaded was seen. The
    /// reload waits until writes go quiet so a burst of CLI calls rebuilds once.
    pending_external_reload: Option<std::time::Instant>,
    /// When the last key, mouse or paste input arrived. An external-write
    /// reload waits until input has been idle so lists don't shift mid-navigation.
    last_input_at: std::time::Instant,
    /// Database and `PRAGMA data_version` last seen by the agent-bridge poll;
    /// a change means another process (an agent, the CLI) wrote to it.
    bridge_seen: Option<(std::path::PathBuf, i64)>,
    /// Last-fetched remote tours (cached to avoid re-fetching after pull)
    cached_remote_tours: Vec<codemark_core::sync::RemoteTourSummary>,
    /// Repos scope (comma-joined `owner/name`) used for the in-flight remote
    /// tours fetch — guards against applying a stale response after the scope changes.
    pending_remote_repos: Option<String>,
    /// Session-level parse cache for live resolution, keyed by language.
    /// Each `ParseCache` is single-language (parser locked at creation).
    /// Used by the synchronous preview paths (init, focus-enter, tours).
    session_cache: HashMap<CodemarkLanguage, ParseCache>,
    /// Parse cache shared with the background preview tasks. Reused across
    /// selections (debounce serializes the tasks, so contention is rare), so
    /// scrolling among bookmarks in the same unchanged file is a cache hit on the
    /// hot async path — not just within a single resolve.
    preview_cache: Arc<Mutex<HashMap<CodemarkLanguage, ParseCache>>>,
    /// Monotonic counter for bookmark preview requests. Bumped on every Content panel
    /// selection change so background results can be matched/discarded.
    preview_seq: u64,
    /// The id of the preview request whose result we currently want to apply.
    /// Results carrying a different id are stale (the selection moved on) and
    /// are dropped — this is how superseded previews are "cancelled".
    active_preview_request: u64,
    /// Epoch for background live-health tasks. Bumped whenever a grammar refresh
    /// (on `FocusGained`) could change how bookmarks resolve, so a `LiveHealthBatch`
    /// computed under an old grammar is discarded instead of overwriting the
    /// freshly-refreshed panels.
    health_generation: u64,

    /// Cached worst-case *live* health per collection id, populated by the
    /// background [`spawn_collection_health_task`](Self::spawn_collection_health_task).
    /// Collection dots and the overview label read from here so they reflect the
    /// current on-disk state of each collection's bookmarks instead of the
    /// persisted snapshot, which goes stale the moment a bookmark's code drifts.
    collection_live_health: HashMap<String, crate::component::HealthStatus>,
    /// Cached *live* health per bookmark id, populated by the background
    /// [`spawn_live_health_task`](Self::spawn_live_health_task) via
    /// [`Event::LiveHealthBatch`]. Bookmark list rows read from here so a tag/branch
    /// filter (or any panel rebuild) renders the already-resolved dot instead of
    /// flashing back to `Unknown` and re-resolving every bookmark against the file.
    /// Refreshed whenever a batch is applied, so it stays current as code drifts.
    bookmark_live_health: HashMap<String, crate::component::HealthStatus>,
    /// ID of the most recent search request, used to discard stale background results.
    pub active_search_request: u64,
    /// Last ID handed to a background reconcile re-run. Drawn from the top
    /// half of the ID space ([`RECONCILE_REQUEST_BASE`]) so a re-run never
    /// advances [`Self::active_search_request`] and makes a user search still
    /// in flight on another tab look stale.
    reconcile_request_seq: u64,
    /// The query and mode that produced the search results currently shown in
    /// each searchable content panel, keyed by the *stable* [`ContentTab`] index
    /// — [`ContentTab::index`], not the configurable display position — so a
    /// reordered tab layout can't shift a recorded context onto another tab.
    /// Only `Bookmarks` and `Collections` are searchable, hence the two slots.
    /// Recorded when a search is dispatched so a refocus reconcile can re-run the
    /// originating search against the current DB, refreshing rows whose record
    /// changed while unfocused — not just dropping ones that were deleted. Only
    /// meaningful while the matching panel `is_search_active`.
    search_contexts: [Option<(String, SearchMode)>; 2],
    /// In-flight background *reconcile* re-runs (a refocus refreshing a semantic
    /// result set against the current DB), mapping each request id to the content
    /// panel index it targets. Their results are applied in place — keeping focus
    /// and selection — rather than jumping onto the results list like a user
    /// search. A map (not a single id) so a refocus can reconcile the Bookmarks
    /// and Collections panels concurrently without one superseding the other.
    reconcile_search_requests: std::collections::HashMap<u64, usize>,
    /// The semantic user search still waiting for results: its request id and
    /// the tab it searches. A reconcile restarts it instead of letting its
    /// result (read from vectors that may since have been rebuilt) land after
    /// the fresh one.
    pending_user_search: Option<(u64, ContentTab)>,
    /// A debounced, not-yet-spawned preview request:
    /// (bookmark_id, label, repo_root, due tick). `repo_root` is the selected
    /// row's owning repo tag (None → focused repo) so the resolve reads from the
    /// right db under multi-select. Coalesces rapid scrolling into a single
    /// resolve once movement settles.
    pending_preview: Option<(String, Option<String>, Option<String>, usize)>,
    /// A spawned-but-not-yet-resolved preview: (label, spawn tick). Used to defer
    /// the loading indicator — the previous preview stays visible and the spinner
    /// only appears if the resolve outlives a short grace period, so fast/cached
    /// resolves never flash an intermediate loading state.
    inflight_preview: Option<(Option<String>, usize)>,
    /// A collection/tour step-preview render is owed but was deferred because a
    /// held key was still repeating. Re-rendering the step's code preview (file
    /// read + syntax highlight + markdown) runs synchronously on the UI thread,
    /// so during a hold it is held back and fired from the tick handler once
    /// movement settles. A single discrete press renders immediately instead and
    /// never sets this.
    step_preview_dirty: bool,
    /// Tick of the most recent pager move, used to tell a discrete press (render
    /// now) from a held-key repeat (defer). `None` until the first move.
    last_step_move_tick: Option<usize>,
    /// Active modal dialog, if any. Captures all input while displayed.
    dialog: Option<ConfirmDialog>,
    /// Branch picker for copying/moving a collection (`c` / `m`). Modal like
    /// `dialog`; the two are never open at once.
    branch_picker: Option<BranchPicker>,
    /// `a` on a thread: the agent session list (see [`agent_picker`]).
    agent_picker: Option<agent_picker::AgentPicker>,
    /// `g` on a bookmark in several collections: which one to go to (see
    /// [`collection_picker`]).
    collection_picker: Option<collection_picker::CollectionPicker>,
    /// Name input for creating or renaming a tag on the Tags tab (`n` / `R`).
    /// Modal like `dialog`.
    tag_input: Option<TagInput>,
    /// Comment being written from the code preview (`c` / `r`). Modal like
    /// `dialog`.
    comment_draft: Option<comment_draft::CommentDraft>,
    /// A transfer plan is running in the background.
    transfer_planning: bool,
    /// A confirmation that arrived while another dialog was open; shown when
    /// that one closes.
    queued_dialog: Option<ConfirmDialog>,
    /// Cached sync-login state, refreshed by [`Self::update_tours_tab_visibility`].
    /// Read every frame by the status-bar/help binding builders to decide whether
    /// to advertise remote actions (e.g. collection Push), so it must not do disk
    /// IO — hence the cache rather than calling [`Self::is_logged_in`] per render.
    logged_in: bool,
}

/// Maximum results returned by a search-bar query (bookmarks or collections,
/// FTS or semantic). Shared so every search path caps consistently.
const SEARCH_RESULT_LIMIT: usize = 20;

/// Compose the composite cache key for a live-health map entry.
///
/// The live-health caches ([`BrowserLayout::bookmark_live_health`] /
/// [`BrowserLayout::collection_live_health`]) are keyed by `(repo_root, id)` so
/// two checked repos holding items with the *same* id (e.g. a published tour
/// imported into both) keep their own health dot instead of cross-contaminating.
/// The separator `\u{1f}` (ASCII unit separator) can appear in neither a
/// filesystem path nor a ULID, so the key is unambiguous. A missing `repo_root`
/// (in-memory/degenerate db paths) folds to the empty prefix — but populate and
/// lookup must then agree on that same `None`, which they do because both derive
/// the root from the same db path.
fn health_key(repo_root: Option<&str>, id: &str) -> String {
    format!("{}\u{1f}{}", repo_root.unwrap_or(""), id)
}

/// The repo-root key for a database, derived the same way
/// [`crate::browser::tabbed_panel::build_merged_content`] and
/// `RightPane::repo_root_of` derive it: `<root>/.codemark/codemark.db` ->
/// `<root>`. `None` for in-memory/degenerate paths (no grandparent). Kept as a
/// single derivation so the string used at *populate* time matches the one a
/// `PanelItem::repo_root()` tag carries at *lookup* time.
fn db_repo_root(db: &codemark_core::storage::db::Database) -> Option<String> {
    db.path().parent().and_then(|p| p.parent()).map(|p| p.to_string_lossy().to_string())
}

/// Resolve a collection's display health: a cached worst-case *live* status of
/// its bookmarks (`live`) wins when a background pass has computed one;
/// otherwise it falls back to the persisted snapshot. Centralizes the
/// `CollectionHealth → HealthStatus` mapping that every panel-build site shares,
/// so the fallback stays consistent.
fn collection_health_status(
    persisted: Option<codemark_core::engine::bookmark::CollectionHealth>,
    live: Option<crate::component::HealthStatus>,
) -> crate::component::HealthStatus {
    use codemark_core::engine::bookmark::CollectionHealth;
    match live {
        Some(h) => h,
        None => match persisted {
            Some(CollectionHealth::Active) => crate::component::HealthStatus::Healthy,
            Some(CollectionHealth::Drifted) => crate::component::HealthStatus::Drifted,
            Some(CollectionHealth::Stale) => crate::component::HealthStatus::Broken,
            None => crate::component::HealthStatus::Unknown,
        },
    }
}

impl BrowserLayout {
    /// Create a new browser layout.
    pub fn new(db: Database, event_handler: crate::event::EventHandler) -> Self {
        use codemark_core::storage::registry;
        let registry = registry::open_registry().expect("Failed to open global registry");

        // Record the change markers before anything is read, so a write that
        // lands while the panels load is caught by the first external-write
        // poll instead of becoming its baseline.
        let db_versions: HashMap<_, _> = events::ChangeMarkers::read(&db)
            .map(|markers| (db.path().to_path_buf(), markers))
            .into_iter()
            .collect();

        // Determine initial focus: if there are no bookmarks in the current database,
        // focus the repos pane (ContextPanel) so the user can select a repository.
        // Otherwise, focus the bookmarks pane (ContentPanel).
        let initial_focus = if db
            .list_bookmarks(&codemark_core::engine::bookmark::BookmarkFilter::default())
            .map(|b| !b.is_empty())
            .unwrap_or(false)
        {
            FocusArea::ContentPanel
        } else {
            FocusArea::ContextPanel
        };

        // Content panel tab layout comes from `[tui].content_tab_order`. Resolved once at
        // construction: reordering tabs mid-session would invalidate the panel
        // positions held by in-flight search/reconcile requests.
        let tui_config = db.path().parent().map(|dir| Config::load_layered(dir).tui);
        let tab_order = tui_config.as_ref().map(ContentTabOrder::from_config).unwrap_or_default();
        let layout_mode =
            LayoutMode::from_config(tui_config.as_ref().and_then(|tui| tui.layout.as_deref()));

        let left_pane = LeftPane::new(&db, &registry, &tab_order);
        let right_pane = RightPane::new(&db);

        // Derive the repo root from the db path the same way `build_repo_items`
        // does: `<root>/.codemark/codemark.db`.
        // In-memory (`:memory:`) paths have no parent, so fall back to the db
        // path itself as the lookup key — `focus_db()` returns the single db
        // regardless.
        let root = db
            .path()
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| db.path().to_path_buf());
        let workspace = RepoWorkspace::from_db(root, db);

        let mut layout = Self {
            left_pane,
            right_pane,
            tab_order,
            focus: initial_focus,
            previous_focus: None,
            finder: None,
            finder_seq: 0,
            launch_dir: std::env::current_dir().ok(),
            registry_client: None,
            last_left_focus: FocusArea::ContentPanel,
            workspace,
            registry,
            pending_command: None,
            pending_notification: None,
            event_handler,
            clipboard: crate::clipboard::Clipboard::new(),
            left_pane_size: LeftPaneSize::Regular,
            right_pane_size: RightPaneSize::Regular,
            details_pane_size: DetailsPaneSize::Regular,
            layout_mode,
            stacked: std::cell::Cell::new(false),
            portrait: std::cell::Cell::new(false),
            previewed_selection: None,
            is_pulling_tour: false,
            pulling_tour_ids: std::collections::HashSet::new(),
            spinning_items: Vec::new(),
            spinner_clear_at: None,
            tick_count: 0,
            db_versions,
            pending_external_reload: None,
            last_input_at: std::time::Instant::now(),
            bridge_seen: None,
            cached_remote_tours: Vec::new(),
            collection_live_health: HashMap::new(),
            bookmark_live_health: HashMap::new(),
            pending_remote_repos: None,
            session_cache: HashMap::new(),
            preview_cache: Arc::new(Mutex::new(HashMap::new())),
            preview_seq: 0,
            active_preview_request: 0,
            health_generation: 0,
            active_search_request: 0,
            reconcile_request_seq: RECONCILE_REQUEST_BASE,
            search_contexts: [None, None],
            reconcile_search_requests: std::collections::HashMap::new(),
            pending_user_search: None,
            pending_preview: None,
            inflight_preview: None,
            step_preview_dirty: false,
            last_step_move_tick: None,
            dialog: None,
            branch_picker: None,
            agent_picker: None,
            collection_picker: None,
            tag_input: None,
            comment_draft: None,
            transfer_planning: false,
            queued_dialog: None,
            // Corrected immediately by update_tours_tab_visibility below.
            logged_in: false,
        };
        layout.update_focus_state();
        layout.sync_steps_tab_label();
        layout.update_tours_tab_visibility();

        // Spawn background live health resolution so bookmark dots update on startup
        if let Ok(all_bookmarks) =
            layout.db().list_bookmarks(&codemark_core::engine::bookmark::BookmarkFilter::default())
        {
            layout.spawn_live_health_task(all_bookmarks);
            layout.spawn_collection_health_task();
        }

        layout
    }

    /// The focused repo's database. Single-repo operations read/write through
    /// this accessor so they act on the currently-focused repo.
    fn db(&self) -> &codemark_core::storage::db::Database {
        self.workspace.focus_db()
    }

    /// Load a collection overview and override its health label with the cached
    /// worst-case *live* status of the collection's bookmarks, so the preview
    /// border label reflects the current on-disk state instead of the persisted
    /// snapshot. When no live pass has run yet, the persisted value (set by
    /// [`RightPane::load_collection_overview`]) stands until the background task
    /// arrives and the handler corrects it.
    fn load_collection_overview_live(&mut self, id: &str, repo_root: Option<&str>) {
        let db = self.workspace.db_for(repo_root);
        self.right_pane.load_collection_overview(db, id);
        let key = health_key(db_repo_root(db).as_deref(), id);
        match self.collection_live_health.get(&key).copied() {
            // A real live status overrides the persisted snapshot.
            Some(h) if h != HealthStatus::Unknown => self.right_pane.overview_health = Some(h),
            // Unknown means the collection has no live bookmarks (empty or
            // all-archived): there is no health to report, so show no label
            // rather than the "Error" label Unknown would otherwise render.
            Some(_) => self.right_pane.overview_health = None,
            None => {}
        }
    }

    /// `search_contexts` slot for the Bookmarks tab (stable, not display, index).
    const SEARCH_CTX_BOOKMARKS: usize = ContentTab::Bookmarks as usize;
    /// `search_contexts` slot for the Collections tab.
    const SEARCH_CTX_COLLECTIONS: usize = ContentTab::Collections as usize;

    /// The Content panel tab currently selected, resolved through the configured
    /// display order.
    ///
    /// `None` only if the selected position is out of range, which the order's
    /// full-permutation guarantee makes unreachable in practice.
    pub(super) fn active_content_tab(&self) -> Option<ContentTab> {
        self.tab_order.tab_at(self.left_pane.content_panel.tabs.selected_index())
    }

    /// The content panel position holding `tab`, for the position-indexed panel
    /// accessors ([`TabbedPanel::get_list_panel_mut`]) and search bookkeeping.
    pub(super) fn tab_position(&self, tab: ContentTab) -> usize {
        self.tab_order.position_of(tab)
    }

    /// Update the right-pane live preview for the active Content panel tab + selection.
    ///
    /// Bookmarks show the bookmark's code content; Collections show a live
    /// collection overview (metadata + steps). Used when focus enters Content panel
    /// and when the active Content panel tab changes, so the preview never lingers on
    /// stale content from a different tab.
    fn update_content_live_preview(&mut self) {
        // Bookmark creation mode owns the right pane: its file preview stays.
        if self.focus != FocusArea::ContentPanel || self.finder.is_some() {
            return;
        }

        let Some(tab) = self.active_content_tab() else {
            return;
        };

        let selected_id = self
            .left_pane
            .content_panel
            .active_panel()
            .and_then(|panel| panel.selected())
            .and_then(|selected| selected.user_data.clone());

        if let Some(id) = selected_id {
            self.preview_content_item(tab, &id);
        }
    }

    /// Refresh the right-pane preview after the active Content tab changed.
    ///
    /// Unlike [`update_content_live_preview`](Self::update_content_live_preview)
    /// — used for init and focus-enter, which resolve synchronously for immediate
    /// feedback and the e2e snapshots — a tab switch routes the *Bookmarks*
    /// preview through the background resolve. Its live tree-sitter resolve can be
    /// slow (a cold/large file, or CPU contention from a concurrent semantic
    /// search still loading its model / resolving list health), and doing it
    /// synchronously here blocked the event loop, so switching back to Bookmarks
    /// after a search felt like a freeze. Collections/Tours overviews are DB-only
    /// (no parse) and stay synchronous.
    fn preview_after_tab_change(&mut self) {
        if self.focus != FocusArea::ContentPanel {
            return;
        }

        let Some(tab) = self.active_content_tab() else {
            return;
        };

        // A background Bookmarks preview spawned on a prior tab must not land on
        // top of another tab's content. The Bookmarks arm re-bumps the request id
        // itself (via `request_bookmark_preview_now`); for the synchronously
        // rendered overview tabs, invalidate any in-flight/pending bookmark
        // preview up front so a late `PreviewReady` is dropped — even when the new
        // tab has no selection to render below (the early return would otherwise
        // leave the stale request active).
        if tab != ContentTab::Bookmarks {
            self.cancel_inflight_preview();
        }

        let selected_id = self
            .left_pane
            .content_panel
            .active_panel()
            .and_then(|panel| panel.selected())
            .and_then(|selected| selected.user_data.clone());

        let Some(id) = selected_id else {
            return;
        };

        match tab {
            ContentTab::Bookmarks => self.request_bookmark_preview_now(&id),
            ContentTab::Collections | ContentTab::Tours => self.preview_content_item(tab, &id),
        }
    }

    /// Whether the user has usable sync credentials (a resolvable server *and* a
    /// token). Drives whether the Tours tab — which lists remote tours — is shown.
    ///
    /// Requires a token, not just a resolvable URL: a direct `default_server`
    /// URL resolves successfully with no token, so checking only `is_ok()` would
    /// keep the tab visible after `codemark auth logout` and let remote actions
    /// run without credentials (they'd just fail).
    fn is_logged_in(&self) -> bool {
        if let Some(dir) = self.db().path().parent() {
            let config = codemark_core::config::Config::load_layered(dir);
            codemark_core::sync::resolve_server_and_token(&config)
                .map(|(_, token)| token.is_some())
                .unwrap_or(false)
        } else {
            false
        }
    }

    /// Show or hide the Content panel Tours tab based on login state. The Tours tab is
    /// the third tab (index 2); hiding it leaves Bookmarks + Collections. If the
    /// Tours tab was selected when hidden, the selection clamps back to
    /// Collections, so the right-pane preview is refreshed to match.
    ///
    /// Tours are also hidden whenever more than one repo is checked: they are backed
    /// by per-repo local collections and a remote server scoped to a single repo set,
    /// and merging tours across repos is out of scope. With exactly one repo checked
    /// Tours behave exactly as before.
    pub(super) fn update_tours_tab_visibility(&mut self) {
        self.logged_in = self.is_logged_in();
        let visible_count = if self.logged_in && !self.workspace.is_multi() { 3 } else { 2 };
        let previous = self.left_pane.content_panel.tabs.selected_index();
        self.left_pane.content_panel.tabs.set_visible_count(visible_count);
        let current = self.left_pane.content_panel.tabs.selected_index();

        if current == previous {
            return;
        }

        // Selection was clamped off the now-hidden Tours tab. Drop any remote-tour
        // overview first: the Tours tab is gone, so its preview must not linger.
        // (Done unconditionally because the clamped-to tab may have no selection
        // to load, in which case the branch below wouldn't refresh the pane.)
        if self.right_pane.active_remote_tour_id.is_some() {
            self.right_pane.clear_preview_state(self.workspace.focus_db());
        }

        // The active tab changed, so bring the tab-dependent chrome along with
        // it: the Filters panel's Branches tab and the right pane's first-tab
        // label. Without this the clamped-to tab can keep showing Branches (which
        // Bookmarks don't have) and a "Steps" label until the next manual switch.
        self.refresh_tags();
        self.sync_steps_tab_label();

        // Then refresh the preview for the clamped-to tab's current selection.
        // `current` is a display position, so it resolves through the order.
        let Some(tab) = self.tab_order.tab_at(current) else {
            return;
        };
        let selected_id = self
            .left_pane
            .content_panel
            .active_panel()
            .and_then(|panel| panel.selected())
            .and_then(|selected| selected.user_data.clone());
        if let Some(id) = selected_id {
            self.on_content_selection_changed(tab, &id);
        }
    }

    /// Route a Content panel item (by user-data id) to the appropriate live preview.
    ///
    /// Synchronous: used for focus-enter / tab-change previews where an instant,
    /// fully-rendered pane is expected (and exercised by the e2e snapshots). The
    /// hot scrolling path uses [`on_content_selection_changed`] instead.
    /// The Content list's active tab and selected item, if any.
    fn content_selection(&self) -> Option<(ContentTab, String)> {
        let tab = self.active_content_tab()?;
        let id = self
            .left_pane
            .content_panel
            .active_panel()
            .and_then(|panel| panel.selected())
            .and_then(|selected| selected.user_data.clone())?;
        Some((tab, id))
    }

    pub(super) fn preview_content_item(&mut self, tab: ContentTab, id: &str) {
        self.previewed_selection = Some((tab, id.to_string()));
        match tab {
            ContentTab::Bookmarks => {
                // Resolve from the selected row's owning repo (owned copy before
                // the &mut borrow of the right pane), so the preview loads from
                // the right db under multi-select.
                let repo_root = self
                    .left_pane
                    .content_panel
                    .active_panel()
                    .and_then(|panel| panel.selected())
                    .and_then(|s| s.repo_root().map(str::to_string));
                self.right_pane.load_bookmark_live(
                    self.workspace.db_for(repo_root.as_deref()),
                    id,
                    &mut self.session_cache,
                );
            }
            ContentTab::Collections => {
                let repo_root = self
                    .left_pane
                    .content_panel
                    .active_panel()
                    .and_then(|panel| panel.selected())
                    .and_then(|s| s.repo_root().map(str::to_string));
                self.load_collection_overview_live(id, repo_root.as_deref());
            }
            ContentTab::Tours => self.preview_tour_item(id),
        }
    }

    /// Render an overview for a Content panel Tours item. The Tours tab mixes local
    /// (pulled) tours, keyed by their collection ID, with remote tours keyed as
    /// `remote:<tour_id>`. Remote items render server metadata so the user can
    /// preview a tour before pulling; local items reuse the collection overview.
    fn preview_tour_item(&mut self, id: &str) {
        if let Some(tour_id) = id.strip_prefix("remote:") {
            match self.cached_remote_tours.iter().find(|t| t.tour_id == tour_id) {
                Some(tour) => self.right_pane.load_tour_overview(tour),
                // No cached summary (e.g. stale selection) — clear stale preview.
                None => self.right_pane.clear_preview_state(self.workspace.focus_db()),
            }
        } else {
            self.load_collection_overview_live(id, None);
        }
    }

    /// Handle a Content panel selection change from keyboard/mouse navigation.
    ///
    /// For Bookmarks this is the lag-prone path (every up/down used to block the
    /// event loop on a tree-sitter resolve + file read + markdown render), so it
    /// is now debounced and resolved on a background task — see
    /// [`request_bookmark_preview`](Self::request_bookmark_preview). Collections
    /// are cheap (no parse) and stay synchronous.
    pub(super) fn on_content_selection_changed(&mut self, tab: ContentTab, id: &str) {
        self.previewed_selection = Some((tab, id.to_string()));
        match tab {
            ContentTab::Bookmarks => self.request_bookmark_preview(id),
            ContentTab::Collections => {
                let repo_root = self
                    .left_pane
                    .content_panel
                    .active_panel()
                    .and_then(|panel| panel.selected())
                    .and_then(|s| s.repo_root().map(str::to_string));
                self.load_collection_overview_live(id, repo_root.as_deref());
            }
            ContentTab::Tours => self.preview_tour_item(id),
        }
    }

    /// Queue a debounced background preview for the given bookmark.
    ///
    /// Moves the selection instantly: it records a pending request but leaves the
    /// *previous* preview on screen (no immediate loading state — see
    /// [`inflight_preview`](Self::inflight_preview)). The resolve is spawned later
    /// from the tick handler once movement settles
    /// (see [`maybe_spawn_pending_preview`]), so a fast scroll through many items
    /// resolves only the final one.
    fn request_bookmark_preview(&mut self, id: &str) {
        self.previewed_selection = Some((ContentTab::Bookmarks, id.to_string()));
        // Re-entering the same already-loaded bookmark needs no work.
        if !self.right_pane.is_loading()
            && self.inflight_preview.is_none()
            && self.right_pane.active_bookmark_id.as_deref() == Some(id)
        {
            // Cancel any debounced request for a *different* bookmark that hasn't
            // fired yet (e.g. A→B→A within one tick): otherwise B's queued task
            // would still spawn and overwrite the already-correct A preview.
            self.pending_preview = None;
            return;
        }

        // Bump the request id so any in-flight/older result is treated as stale.
        self.preview_seq = self.preview_seq.wrapping_add(1);
        self.active_preview_request = self.preview_seq;

        // Cancel any in-flight loading state for the previous selection. This
        // prevents the grace period from expiring and showing the wrong file
        // label while the new selection is still debouncing.
        self.inflight_preview = None;
        if self.right_pane.is_loading() {
            self.right_pane.finish_loading();
        }

        // Label the (eventual) loading indicator with the selected row's path,
        // and capture its owning repo tag (both cheap, read from the
        // already-rendered list item) so the resolve targets the right db.
        let (label, repo_root) = self
            .left_pane
            .content_panel
            .active_panel()
            .and_then(|panel| panel.selected())
            .map(|selected| {
                (Some(selected.text().to_string()), selected.repo_root().map(str::to_string))
            })
            .unwrap_or((None, None));

        // Debounce: fire one tick from now; rapid moves keep resetting this.
        self.pending_preview =
            Some((id.to_string(), label, repo_root, self.tick_count + PREVIEW_DEBOUNCE_TICKS));
    }

    /// Resolve the selected bookmark's preview on a background task *immediately*,
    /// without the [`request_bookmark_preview`](Self::request_bookmark_preview)
    /// debounce.
    ///
    /// Used for discrete actions (a tab switch) where there's no fast scroll to
    /// coalesce, so the resolve should start at once — but still off the event
    /// loop, so a slow live resolve or CPU contention from a concurrent search
    /// can't freeze the UI the way the old synchronous preview path did. The
    /// loading indicator shows right away (replacing any overview from the tab we
    /// left) so the pane doesn't linger on stale content while the resolve runs.
    fn request_bookmark_preview_now(&mut self, id: &str) {
        self.previewed_selection = Some((ContentTab::Bookmarks, id.to_string()));
        // Bump the request id so any in-flight/older result is treated as stale,
        // and drop any queued debounced request for a prior selection.
        self.preview_seq = self.preview_seq.wrapping_add(1);
        self.active_preview_request = self.preview_seq;
        self.pending_preview = None;

        let (label, repo_root) = self
            .left_pane
            .content_panel
            .active_panel()
            .and_then(|panel| panel.selected())
            .map(|selected| {
                (Some(selected.text().to_string()), selected.repo_root().map(str::to_string))
            })
            .unwrap_or((None, None));

        // Show the loading indicator immediately (a tab switch is discrete, not a
        // scroll, so nothing flashes on rapid moves), then resolve in the
        // background; the result arrives via `PreviewReady`.
        self.right_pane.begin_bookmark_loading(label.clone());
        self.inflight_preview = Some((label, self.tick_count));
        self.spawn_preview_task(id.to_string(), repo_root);
    }

    /// Invalidate any pending or in-flight bookmark preview so a stale async
    /// result can't clobber a subsequent *synchronous* render.
    ///
    /// [`update_content_live_preview`](Self::update_content_live_preview) loads
    /// the selected bookmark synchronously and authoritatively. If a debounced
    /// or in-flight resolve from an earlier navigation is still outstanding, its
    /// `PreviewReady` would otherwise arrive afterward and overwrite the pane
    /// with a now-stale preview. Bumping the request id makes that result get
    /// dropped on arrival (id mismatch), and clearing the debounce/in-flight
    /// bookkeeping stops a queued task from spawning. Mirrors the cancellation
    /// in [`request_bookmark_preview`](Self::request_bookmark_preview).
    pub(super) fn cancel_inflight_preview(&mut self) {
        self.preview_seq = self.preview_seq.wrapping_add(1);
        self.active_preview_request = self.preview_seq;
        self.pending_preview = None;
        self.inflight_preview = None;
        if self.right_pane.is_loading() {
            self.right_pane.finish_loading();
        }
    }

    /// Sync the right pane's first tab label based on the active Content panel tab.
    /// Shows "Content" when on Bookmarks (single items), "Steps" otherwise (collections/tours).
    fn sync_steps_tab_label(&mut self) {
        let content_tab = self.active_content_tab();
        let label = match content_tab {
            Some(ContentTab::Bookmarks) => "Content",
            _ => "Steps",
        };
        tracing::debug!(
            target: "codemark::ui",
            ?content_tab,
            new_label = %label,
            "syncing right pane tab label"
        );
        self.right_pane.steps.tabs.set_tab_label(0, label);
    }

    /// Queue an external command to be executed by the TUI host.
    pub fn set_pending_command(&mut self, cmd: ExternalCommand) {
        self.pending_command = Some(cmd);
    }

    /// Take the pending external command, if any.
    pub fn take_pending_command(&mut self) -> Option<ExternalCommand> {
        self.pending_command.take()
    }

    /// Re-scan the grammar cache and drop everything that was resolved under
    /// the previous set of grammars, so the next resolution uses the new ones.
    ///
    /// Shared by `FocusGained` (a grammar installed from the CLI meanwhile)
    /// and [`reload_grammars`](Self::reload_grammars) (one installed from the
    /// Languages tab).
    ///
    /// Unless `force` is set, the parse caches are kept when the re-scan finds
    /// the same grammars. Dropping them means recompiling every WASM grammar's
    /// parser on the UI thread, and `FocusGained` fires on every tab switch.
    /// In-flight health and preview results are discarded either way: the
    /// panels are about to be rebuilt, and a result computed before the
    /// rebuild (say, from a file edited while unfocused) must not overwrite it.
    pub(crate) fn forget_grammar_state(&mut self, force: bool) {
        // Re-scan the
        // grammar cache so live resolution picks up new languages instead
        // of retaining the startup snapshot until the process restarts.
        let changed = codemark_core::parser::registry::LanguageRegistry::refresh();
        if changed || force {
            self.drop_parse_caches();
            // A grammar installed elsewhere (the CLI) while the finder is
            // open: its `no grammar` tags and blocked file catch up.
            if self.finder.is_some() {
                self.finder_grammars_changed();
            }
        } else {
            tracing::debug!(target: "codemark::ui", "grammars unchanged; keeping parse caches");
        }
        // Advance the health epoch so any live-health task spawned before
        // now is discarded on arrival rather than overwriting the panels
        // we're about to rebuild.
        self.health_generation = self.health_generation.wrapping_add(1);
        tracing::debug!(
            target: "codemark::ui",
            health_generation = self.health_generation,
            "advanced health epoch on grammar refresh"
        );
        // Same hazard for the bookmark preview: bumping the request id
        // drops any in-flight/queued preview result.
        self.cancel_inflight_preview();
    }

    /// Drop the parsers and parse trees built from the previous grammars.
    fn drop_parse_caches(&mut self) {
        // The parse caches key their `Parser`/`Profile` by language name,
        // so after a refresh an *updated* grammar would still be served
        // from the old cached parser. Drop both the synchronous session
        // cache and the background preview cache so the next resolution
        // rebuilds against the freshly discovered grammar.
        self.session_cache.clear();
        self.preview_cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Pick up a grammar installed from inside the TUI: forget grammar state,
    /// then rebuild the panels so bookmarks that showed "No grammar" resolve.
    pub fn reload_grammars(&mut self) {
        tracing::debug!(target: "codemark::ui", "reloading grammars after an in-app install");
        self.forget_grammar_state(true);
        self.refresh_all_panels_preserving_search();
        self.reconcile_preserved_search_rows();
    }

    /// Give the layout the grammar registry client, so bookmark creation mode
    /// can name the grammar a file needs from its cached index.
    pub fn set_registry_client(
        &mut self,
        client: codemark_core::grammar::registry_source::RegistryClient,
    ) {
        self.registry_client = Some(client);
    }

    /// The language of the previewed bookmark when it shows "No grammar": what
    /// the `I` key offers to install.
    pub fn missing_grammar_language(&self) -> Option<String> {
        // In bookmark creation mode, the previewed file's.
        if let Some(language) = self.finder_missing_grammar() {
            return language;
        }
        // Right after the selection moves, the pane still shows the *previous*
        // bookmark until the new preview resolves. Offering its grammar then
        // would install the wrong language, so only answer for a preview that
        // matches the current selection.
        let preview_settled = self.pending_preview.is_none()
            && self.inflight_preview.is_none()
            && !self.right_pane.is_loading();
        if !preview_settled {
            return None;
        }
        self.right_pane.missing_grammar_language().map(str::to_string)
    }

    /// A handle for sending events back to the main loop from a background task.
    pub fn event_sender(&self) -> crate::event::EventHandler {
        self.event_handler.clone()
    }

    /// Take the pending heal notification, if any.
    pub fn take_pending_notification(&mut self) -> Option<HealNotification> {
        self.pending_notification.take()
    }

    /// Execute a search based on the current search bar query and mode.
    pub fn execute_search(&mut self) {
        let query = self.left_pane.search.query().to_string();
        if query.is_empty() {
            // An empty query restores the full list — the same effect as Esc's
            // "clear search", but without moving focus, so the user can start a
            // new query immediately. Drop any in-flight search, clear the
            // recorded search contexts, and rebuild the panels from the DB.
            self.clear_search_requests();
            self.refresh_all_panels();
            return;
        }

        // A user-initiated search supersedes any in-flight reconcile; drop their
        // markers so late results aren't mistaken for an in-place refresh.
        self.reconcile_search_requests.clear();
        self.active_search_request = self.active_search_request.wrapping_add(1);
        let request_id = self.active_search_request;

        let mode = self.left_pane.search.mode();
        let tab = match self.active_content_tab() {
            Some(ContentTab::Collections) => ContentTab::Collections,
            _ => ContentTab::Bookmarks,
        };
        self.pending_user_search = (mode == SearchMode::Semantic).then_some((request_id, tab));

        // The active Content panel tab decides what the query searches: the
        // Collections tab searches collections (name/description/tags), every
        // other tab searches bookmarks. Record the query+mode against the target
        // panel so a later refocus reconcile can re-run this exact search.
        if tab == ContentTab::Collections {
            self.search_contexts[Self::SEARCH_CTX_COLLECTIONS] = Some((query.clone(), mode));
            self.execute_collection_search(request_id, mode, query);
            return;
        }
        self.search_contexts[Self::SEARCH_CTX_BOOKMARKS] = Some((query.clone(), mode));
        self.execute_bookmark_search(request_id, mode, query);
    }

    /// Drop every in-flight search (user and reconcile) and the recorded
    /// search contexts, so no late result can narrow the cleared lists.
    pub(super) fn clear_search_requests(&mut self) {
        self.reconcile_search_requests.clear();
        self.pending_user_search = None;
        self.active_search_request = self.active_search_request.wrapping_add(1);
        self.search_contexts = [None, None];
    }

    /// The tab of the semantic user search still waiting for results, if it
    /// is the current request.
    fn pending_user_search_tab(&self) -> Option<ContentTab> {
        self.pending_user_search
            .filter(|(id, _)| *id == self.active_search_request)
            .map(|(_, tab)| tab)
    }

    /// Forget the pending user search once `request_id`'s result or error
    /// has arrived.
    pub(super) fn settle_user_search(&mut self, request_id: u64) {
        if self.pending_user_search.is_some_and(|(id, _)| id == request_id) {
            self.pending_user_search = None;
        }
    }

    /// Run the pending user search on `tab` again under a new request id, so
    /// its earlier result is dropped and the new one reads current vectors.
    fn restart_user_search(&mut self, tab: ContentTab, query: String) {
        self.active_search_request = self.active_search_request.wrapping_add(1);
        let request_id = self.active_search_request;
        self.pending_user_search = Some((request_id, tab));
        tracing::debug!(target: "codemark::ui", request_id, "restarting a pending search");
        match tab {
            ContentTab::Collections => {
                self.execute_collection_search(request_id, SearchMode::Semantic, query)
            }
            _ => self.execute_bookmark_search(request_id, SearchMode::Semantic, query),
        }
    }

    /// The focus repo's `(display_name, root)` tag, matching what a merged row
    /// and the live-health cache use. `root` is the empty string for
    /// in-memory/degenerate db paths (mirrors [`db_repo_root`] folding `None` to
    /// the empty prefix), so a focus-tagged hit's health key agrees with the
    /// focus keying used before fan-out.
    fn focus_repo_tag(&self) -> (String, String) {
        let root = db_repo_root(self.db()).unwrap_or_default();
        let name = crate::browser::tabbed_panel::repo_display_name(std::path::Path::new(&root));
        (name, root)
    }

    /// Run an FTS bookmark search across every checked repo, tagging each hit
    /// with its owning repo. Returns the first db error encountered. In
    /// single-repo mode this is exactly one `search_bookmarks` call, identical to
    /// the pre-fan-out behavior.
    fn fts_bookmark_hits(
        workspace: &RepoWorkspace,
        query: &str,
    ) -> codemark_core::error::Result<Vec<crate::event::BookmarkHit>> {
        let mut hits = Vec::new();
        for (root, db) in workspace.dbs() {
            let bookmarks = db.search_bookmarks(Some(query), None, None, None, None, None, None)?;
            let repo_name = crate::browser::tabbed_panel::repo_display_name(root);
            let repo_root = root.to_string_lossy().into_owned();
            for bookmark in bookmarks {
                hits.push(crate::event::BookmarkHit {
                    repo_name: repo_name.clone(),
                    repo_root: repo_root.clone(),
                    bookmark,
                });
            }
        }
        Ok(hits)
    }

    /// Run an FTS collection search across every checked repo, tagging each hit
    /// with its owning repo and carrying the collection's bookmark count. Each
    /// repo's results are truncated to [`SEARCH_RESULT_LIMIT`], matching the
    /// single-repo behavior. Returns the first db error encountered.
    fn fts_collection_hits(
        workspace: &RepoWorkspace,
        query: &str,
    ) -> codemark_core::error::Result<Vec<crate::event::CollectionHit>> {
        let mut hits = Vec::new();
        for (root, db) in workspace.dbs() {
            let mut collections = db.search_collections(Some(query), None)?;
            collections.truncate(SEARCH_RESULT_LIMIT);
            let repo_name = crate::browser::tabbed_panel::repo_display_name(root);
            let repo_root = root.to_string_lossy().into_owned();
            for (collection, count) in collections {
                hits.push(crate::event::CollectionHit {
                    repo_name: repo_name.clone(),
                    repo_root: repo_root.clone(),
                    collection,
                    count,
                });
            }
        }
        Ok(hits)
    }

    /// Execute a bookmark search for `query`, emitting `SearchResults` (or
    /// `SearchError`). FTS runs synchronously (a fast `LIKE` scan); semantic
    /// search runs on a blocking task since it loads an embedding model. Split
    /// out of [`Self::execute_search`] so a refocus reconcile can re-run the
    /// bookmark search directly, independent of the selected tab.
    fn execute_bookmark_search(&mut self, request_id: u64, mode: SearchMode, query: String) {
        let event_handler = self.event_handler.clone();

        match mode {
            SearchMode::Fts => {
                // FTS search can be done synchronously as it's usually fast.
                // Fan out across every checked repo and tag each hit with its
                // owning repo so selection/preview/health resolve per repo. In
                // single-repo mode this is exactly one db, identical to before.
                match Self::fts_bookmark_hits(&self.workspace, &query) {
                    Ok(hits) => {
                        let _ = event_handler.send(Event::SearchResults { request_id, hits });
                    }
                    Err(e) => {
                        let _ = event_handler
                            .send(Event::SearchError { request_id, msg: e.to_string() });
                    }
                }
            }
            // When built without the `semantic` feature the search bar can never
            // enter Semantic mode (the toggle/Ctrl+s are gone), so this arm is
            // unreachable; keep it as a no-op that drops the captured values.
            #[cfg(not(feature = "semantic"))]
            SearchMode::Semantic => {
                let _ = (request_id, query);
            }
            #[cfg(feature = "semantic")]
            SearchMode::Semantic => {
                // Model/metric/threshold are resolved once from the FOCUS repo's
                // config and applied to every checked repo (v1 assumes a shared
                // embedding model across repos — see the design's known limits).
                let Some(codemark_dir) = self.db().path().parent() else {
                    return;
                };
                let config = Config::load_layered(codemark_dir);

                // Capture every checked repo's (name, root, db path) before the
                // spawn; Database isn't Send, so the task reopens by path.
                let repos = self.semantic_repo_targets();

                tokio::task::spawn_blocking(move || {
                    let model = config
                        .semantic
                        .model
                        .as_deref()
                        .and_then(|m| m.parse::<EmbeddingModel>().ok())
                        .unwrap_or(EmbeddingModel::AllMiniLmL6V2);
                    let distance_metric = config.semantic.get_distance_metric();
                    let threshold = config.semantic.effective_threshold();
                    let models_dir = config.semantic.get_models_dir();
                    let semantic_repo =
                        SemanticRepo::with_config(models_dir, model, distance_metric, threshold);

                    let handle = tokio::runtime::Handle::current();
                    // Embed the query ONCE (loads the model), then search each
                    // repo's db with the same vector — no per-repo model reload.
                    let embedding = match tokio::task::block_in_place(|| {
                        handle.block_on(semantic_repo.embed_query(&query))
                    }) {
                        Ok(e) => e,
                        Err(e) => {
                            let _ = event_handler
                                .send(Event::SearchError { request_id, msg: e.to_string() });
                            return;
                        }
                    };

                    // Score hits across all checked repos, resolving each to its
                    // full bookmark from its own db (open once per repo).
                    let mut scored: Vec<(f64, crate::event::BookmarkHit)> = Vec::new();
                    for (repo_name, repo_root, db_path) in &repos {
                        let Ok(db) = Database::open(db_path) else { continue };
                        // A repo with no vec index / a dimension mismatch simply
                        // contributes nothing rather than failing the whole query.
                        let Ok(results) = semantic_repo.search_prepared(
                            db.conn(),
                            &embedding,
                            SEARCH_RESULT_LIMIT,
                            threshold,
                        ) else {
                            continue;
                        };
                        for r in results {
                            if let Ok(Some(bookmark)) = db.get_bookmark(&r.id) {
                                scored.push((
                                    r.distance,
                                    crate::event::BookmarkHit {
                                        repo_name: repo_name.clone(),
                                        repo_root: repo_root.clone(),
                                        bookmark,
                                    },
                                ));
                            }
                        }
                    }
                    // Global rank by ascending distance, cap at the limit.
                    scored
                        .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                    scored.truncate(SEARCH_RESULT_LIMIT);
                    let hits = scored.into_iter().map(|(_, hit)| hit).collect();
                    let _ = event_handler.send(Event::SearchResults { request_id, hits });
                });
            }
        }
    }

    #[cfg(feature = "semantic")]
    /// The (repo_name, repo_root, db_path) of every checked repo, for capturing
    /// before a `spawn_blocking` semantic search (Database isn't Send, so the
    /// task reopens each db by path). In single-repo mode this is one entry.
    fn semantic_repo_targets(&self) -> Vec<(String, String, std::path::PathBuf)> {
        self.workspace
            .dbs()
            .map(|(root, db)| {
                let name = crate::browser::tabbed_panel::repo_display_name(root);
                (name, root.to_string_lossy().into_owned(), db.path().to_path_buf())
            })
            .collect()
    }

    /// Execute a search over collections (name/description/tags) for the current
    /// query, emitting `CollectionSearchResults` (or `SearchError`).
    ///
    /// FTS runs synchronously (a fast `LIKE` scan); semantic search runs on a
    /// blocking task like the bookmark path, since it loads an embedding model.
    fn execute_collection_search(&mut self, request_id: u64, mode: SearchMode, query: String) {
        let event_handler = self.event_handler.clone();
        // Log the mode, not the query text (queries may be sensitive).
        let mode_label = match mode {
            SearchMode::Fts => "fts",
            SearchMode::Semantic => "semantic",
        };
        tracing::debug!(
            target: "codemark::ui",
            request_id,
            mode = mode_label,
            "collection search dispatched"
        );

        match mode {
            // Fan out across every checked repo, tagging each hit with its
            // owning repo; single-repo mode is exactly one db as before.
            SearchMode::Fts => match Self::fts_collection_hits(&self.workspace, &query) {
                Ok(hits) => {
                    tracing::debug!(
                        target: "codemark::ui",
                        request_id,
                        mode = mode_label,
                        result_count = hits.len(),
                        "collection search completed"
                    );
                    let _ = event_handler.send(Event::CollectionSearchResults { request_id, hits });
                }
                Err(e) => {
                    tracing::debug!(
                        target: "codemark::ui",
                        request_id,
                        mode = mode_label,
                        error = %e,
                        "collection search failed"
                    );
                    let _ =
                        event_handler.send(Event::SearchError { request_id, msg: e.to_string() });
                }
            },
            // Unreachable without the `semantic` feature (see the bookmark path).
            #[cfg(not(feature = "semantic"))]
            SearchMode::Semantic => {
                let _ = (request_id, query);
            }
            #[cfg(feature = "semantic")]
            SearchMode::Semantic => {
                // Model/metric/threshold resolved once from the focus repo's
                // config, applied to every checked repo (v1 shared-model assumption).
                let Some(codemark_dir) = self.db().path().parent() else {
                    return;
                };
                let config = Config::load_layered(codemark_dir);
                let repos = self.semantic_repo_targets();

                tokio::task::spawn_blocking(move || {
                    let model = config
                        .semantic
                        .model
                        .as_deref()
                        .and_then(|m| m.parse::<EmbeddingModel>().ok())
                        .unwrap_or(EmbeddingModel::AllMiniLmL6V2);
                    let distance_metric = config.semantic.get_distance_metric();
                    let threshold = config.semantic.effective_threshold();
                    let models_dir = config.semantic.get_models_dir();
                    let semantic_repo =
                        SemanticRepo::with_config(models_dir, model, distance_metric, threshold);

                    let handle = tokio::runtime::Handle::current();
                    // Embed once, then search each repo's collection index with
                    // the same vector.
                    let embedding = match tokio::task::block_in_place(|| {
                        handle.block_on(semantic_repo.embed_query(&query))
                    }) {
                        Ok(e) => e,
                        Err(e) => {
                            let _ = event_handler
                                .send(Event::SearchError { request_id, msg: e.to_string() });
                            return;
                        }
                    };

                    let mut scored: Vec<(f64, crate::event::CollectionHit)> = Vec::new();
                    for (repo_name, repo_root, db_path) in &repos {
                        let Ok(db) = Database::open(db_path) else { continue };
                        let Ok(results) = semantic_repo.search_collections_prepared(
                            db.conn(),
                            &embedding,
                            SEARCH_RESULT_LIMIT,
                            threshold,
                        ) else {
                            continue;
                        };
                        for r in results {
                            if let Ok(Some(collection)) = db.get_collection_by_id(&r.id) {
                                let count = db
                                    .list_bookmarks_in_collection(&collection.id)
                                    .map(|b| b.len())
                                    .unwrap_or(0);
                                scored.push((
                                    r.distance,
                                    crate::event::CollectionHit {
                                        repo_name: repo_name.clone(),
                                        repo_root: repo_root.clone(),
                                        collection,
                                        count,
                                    },
                                ));
                            }
                        }
                    }
                    scored
                        .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                    scored.truncate(SEARCH_RESULT_LIMIT);
                    let hits: Vec<_> = scored.into_iter().map(|(_, hit)| hit).collect();
                    tracing::debug!(
                        target: "codemark::ui",
                        request_id,
                        mode = mode_label,
                        result_count = hits.len(),
                        "collection search completed"
                    );
                    let _ = event_handler.send(Event::CollectionSearchResults { request_id, hits });
                });
            }
        }
    }

    /// Reset the caches and derived state that become stale after the workspace
    /// scope (or focus) changes, then rebuild every panel.
    ///
    /// Called by the multi-select Repos toggle so it takes the same clears as
    /// any scope change: the live-health caches, the health epoch bump (so an
    /// in-flight task for a dropped repo can't repopulate a freshly-cleared
    /// cache or panel dot with a stale status), the remote-tour caches, and the
    /// head commit.
    pub(super) fn after_scope_change(&mut self) {
        self.right_pane.refresh_head_commit(self.workspace.focus_db());
        self.collection_live_health.clear();
        self.bookmark_live_health.clear();
        self.health_generation = self.health_generation.wrapping_add(1);
        self.cached_remote_tours.clear();
        self.pending_remote_repos = None;
        self.right_pane.active_remote_tour_id = None;
        self.refresh_all_panels();
        // Bookmark creation mode lists the checked repos' files.
        if self.finder.is_some() {
            self.spawn_finder_index();
        }
    }

    /// Minimum number of ticks a spinner must run before clearing (one visual cycle).
    const SPINNER_MIN_TICKS: usize = 5;

    /// Add a spinner to a panel item. The spinner animates on each tick.
    fn add_spinner(&mut self, user_data_key: &str, tab_index: usize) {
        if let Some(panel) = self.left_pane.content_panel.get_list_panel_mut(tab_index) {
            panel.update_item_spinner(user_data_key, Some("\u{28cb}"));
        }
        self.spinner_clear_at = None;
        self.spinning_items.push(SpinningItem {
            user_data_key: user_data_key.to_string(),
            tab_index,
            start_tick: self.tick_count,
        });
    }

    /// Schedule spinners to be cleared after completing at least one full cycle.
    /// If no spinners are active, refreshes panels immediately.
    fn schedule_clear_spinners(&mut self) {
        if self.spinning_items.is_empty() {
            // No spinners to clear — still refresh panels for the completed operation
            self.refresh_all_panels();
            if std::mem::take(&mut self.is_pulling_tour) {
                self.rebuild_tours_panel();
            }
            return;
        }
        // Find the earliest start tick among active spinners
        let earliest_start = self.spinning_items.iter().map(|s| s.start_tick).min().unwrap();
        let elapsed = self.tick_count.wrapping_sub(earliest_start);
        if elapsed >= Self::SPINNER_MIN_TICKS {
            // Already completed a full cycle — clear immediately
            self.finish_clear_spinners();
        } else {
            // Defer until the cycle completes
            self.spinner_clear_at = Some(earliest_start.wrapping_add(Self::SPINNER_MIN_TICKS));
        }
    }

    /// Actually remove all spinners and refresh panels.
    fn finish_clear_spinners(&mut self) {
        self.spinner_clear_at = None;
        for item in self.spinning_items.drain(..) {
            if let Some(panel) = self.left_pane.content_panel.get_list_panel_mut(item.tab_index) {
                panel.update_item_spinner(&item.user_data_key, None);
            }
        }
        self.refresh_all_panels();
        // Rebuild the hybrid local+remote Tours view after refresh_all_panels
        // (which only shows DB-local data). This must come second so the remote
        // tours are overlaid on top of the fresh local list.
        if std::mem::take(&mut self.is_pulling_tour) {
            self.rebuild_tours_panel();
        }
    }

    /// Start healing the currently selected bookmark(s) based on focus.
    ///
    /// This spawns an async background task to perform the heal operation.
    /// When complete, a HealComplete event will be sent with the result.
    pub fn start_heal_selection(&mut self) {
        let event_handler = self.event_handler.clone();

        // Spinner positions, resolved before the panel borrow below (they come
        // from `self`, which that borrow freezes).
        let bookmarks_pos = self.tab_position(ContentTab::Bookmarks);
        let active_pos = self.left_pane.content_panel.tabs.selected_index();
        let active_tab = self.active_content_tab();

        // Determine the heal target and the item to show a spinner on, plus the
        // owning repo of the selection so the heal runs against that repo's db.
        // heal_item is (user_data_key, panel_tab_index) for spinner animation.
        let (target, heal_item, selected_repo_root): (
            Option<HealTarget>,
            Option<(String, usize)>,
            Option<String>,
        ) = match self.focus {
            FocusArea::ContentPanel => {
                // Capture the selected row's owning repo up front (owned) so the
                // db-path resolution below doesn't overlap the panel borrow.
                let selected_repo_root = self
                    .left_pane
                    .content_panel
                    .active_panel()
                    .and_then(|panel| panel.selected())
                    .and_then(|s| s.repo_root().map(str::to_string));
                if let Some(panel) = self.left_pane.content_panel.active_panel() {
                    let tab = active_tab;
                    match tab {
                        Some(tabs::ContentTab::Bookmarks) => {
                            // Heal selected bookmark
                            let selected = panel.selected();
                            let user_data = selected.and_then(|s| s.user_data.clone());
                            (
                                user_data.clone().map(HealTarget::Bookmark),
                                user_data.map(|ud| (ud, bookmarks_pos)),
                                selected_repo_root,
                            )
                        }
                        Some(tabs::ContentTab::Collections) | Some(tabs::ContentTab::Tours) => {
                            // Heal all bookmarks in collection/tour
                            let selected = panel.selected();
                            let result = selected.and_then(|s| {
                                if let Some(id) = &s.user_data {
                                    Some((
                                        HealTarget::Collection(id.clone()),
                                        (id.clone(), active_pos),
                                    ))
                                } else {
                                    // Fallback to name lookup if user_data is missing.
                                    // Resolve against the selected row's repo db.
                                    let name = s.text().to_string();
                                    self.workspace
                                        .db_for(selected_repo_root.as_deref())
                                        .get_collection_by_name(&name)
                                        .ok()
                                        .flatten()
                                        .map(|c| {
                                            (
                                                HealTarget::Collection(c.id.clone()),
                                                (c.id, active_pos),
                                            )
                                        })
                                }
                            });
                            match result {
                                Some((target, item)) => {
                                    (Some(target), Some(item), selected_repo_root)
                                }
                                None => (None, None, None),
                            }
                        }
                        None => (None, None, None),
                    }
                } else {
                    (None, None, None)
                }
            }
            FocusArea::Main => {
                // Heal the currently displayed bookmark in preview. Its owning repo
                // is the active preview's repo (tracked on the right pane).
                let repo_root = self.right_pane.active_repo_root.clone();
                let result =
                    self.right_pane.steps_data.get(self.right_pane.pager_current).map(|step| {
                        let id = step.bookmark.id.clone();
                        (HealTarget::Bookmark(id.clone()), (id, bookmarks_pos))
                    });
                match result {
                    Some((target, item)) => (Some(target), Some(item), repo_root),
                    None => (None, None, None),
                }
            }
            _ => (None, None, None),
        };

        // Resolve the db path from the selected item's repo (None → focused repo).
        let db_path = self.workspace.db_for(selected_repo_root.as_deref()).path().to_path_buf();

        let Some(target) = target else {
            // No valid target - show error directly (don't send an event that
            // could interfere with an in-flight heal's spinner lifecycle)
            self.pending_notification = Some(HealNotification {
                message: "Nothing selected to heal".to_string(),
                success: false,
            });
            return;
        };

        // Show spinner on the healing item
        if let Some((ref user_data_key, tab_index)) = heal_item {
            self.add_spinner(user_data_key, tab_index);
        }

        // Spawn a background task to perform the heal.
        // Note: We use spawn_blocking because Database is not Send/Sync (rusqlite limitation).
        // This runs the blocking database operations on a dedicated thread pool.
        tokio::task::spawn_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            handle.block_on(data::perform_heal(db_path, target, event_handler))
        });
    }

    /// Start pushing the currently selected collection to the server.
    ///
    /// This spawns an async background task to perform the push operation.
    /// When complete, a SyncComplete event will be sent with the result.
    pub fn start_push_collection(&mut self) {
        let db_path = self.db().path().to_path_buf();
        let event_handler = self.event_handler.clone();

        // Get the selected collection
        let target = if self.focus == FocusArea::ContentPanel {
            if let Some(panel) = self.left_pane.content_panel.active_panel() {
                if let Some(ContentTab::Collections) = self.active_content_tab() {
                    panel.selected().and_then(|s| {
                        if let Some(id) = &s.user_data {
                            Some(id.clone())
                        } else {
                            // Fallback to name lookup if user_data is missing
                            let name = s.text().to_string();
                            self.db().get_collection_by_name(&name).ok().flatten().map(|c| c.id)
                        }
                    })
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let Some(collection_id) = target else {
            let _ = event_handler
                .send(Event::SyncComplete("No collection selected".to_string(), false));
            return;
        };

        // Show a spinner on the collection item being pushed. The spinner is
        // cleared when the SyncComplete event triggers schedule_clear_spinners().
        self.add_spinner(&collection_id, self.tab_position(ContentTab::Collections));

        // Get config for the push operation
        let codemark_dir = match self.db().path().parent() {
            Some(dir) => dir.to_path_buf(),
            None => {
                let _ = event_handler
                    .send(Event::SyncComplete("Failed to get config directory".to_string(), false));
                return;
            }
        };

        let config = Config::load_layered(&codemark_dir);
        let project_root = codemark_dir.parent().unwrap_or(&codemark_dir).to_path_buf();

        // Resolve server URL and token using the helper from core crate
        let (server_url, token) = match codemark_core::sync::resolve_server_and_token(&config) {
            Ok(result) => result,
            Err(e) => {
                let _ = event_handler
                    .send(Event::SyncComplete(format!("Failed to resolve server: {}", e), false));
                return;
            }
        };

        tokio::task::spawn_blocking(move || {
            let handle = tokio::runtime::Handle::current();

            let result = handle.block_on(async {
                let db = Database::open(&db_path)?;
                let collection = db.get_collection_by_id(&collection_id)?.ok_or_else(|| {
                    codemark_core::error::Error::Input("Collection not found".to_string())
                })?;

                let sync_opts = codemark_core::sync::SyncOptions {
                    collection_id: collection.id.clone(),
                    server_url: server_url.clone(),
                    direction: codemark_core::sync::SyncDirection::Push,
                    token,
                    visibility: Some("public".to_string()),
                    title: None,
                    description: None,
                    dry_run: false,
                    save_name: None,
                    db: Some(db),
                    project_root: Some(project_root.to_string_lossy().to_string()),
                    config: Some(config),
                };

                codemark_core::sync::sync(sync_opts).await
            });

            match result {
                Ok(()) => {
                    let _ = event_handler.send(Event::SyncComplete(
                        "Collection published successfully".to_string(),
                        true,
                    ));
                    // Trigger a refresh
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let _ = event_handler.send(Event::Tick);
                }
                Err(e) => {
                    let _ = event_handler
                        .send(Event::SyncComplete(format!("Push failed: {}", e), false));
                }
            }
        });
    }

    /// Fetch remote tours from the server in the background.
    ///
    /// On completion, merges results into the Tours tab panel.
    pub fn fetch_remote_tours(&mut self) {
        let event_handler = self.event_handler.clone();

        // Resolve server URL and token
        let codemark_dir = match self.db().path().parent() {
            Some(dir) => dir.to_path_buf(),
            None => {
                let _ = event_handler.send(Event::RemoteToursFetchError(
                    "Failed to get config directory".to_string(),
                ));
                return;
            }
        };

        let config = Config::load_layered(&codemark_dir);

        let (server_url, token) = match codemark_core::sync::resolve_server_and_token(&config) {
            Ok(result) => result,
            Err(e) => {
                let _ = event_handler
                    .send(Event::RemoteToursFetchError(format!("Failed to resolve server: {}", e)));
                return;
            }
        };

        // Build the repo scope from the repos *selected* (active) in the Repos
        // panel (Context panel tab 0) — not every repo in the registry. Each item carries
        // the owner (secondary text) and name (primary text). `GET /tours` is an
        // authorization-scoped lookup, so we name the selected repos in one
        // `repos=a/b,c/d` request rather than one request per repo.
        let mut repos: Vec<String> = Vec::new();
        if let Some(TabContent::List(panel)) = self.left_pane.context_panel.panels.first() {
            for item in panel.all_items().iter().filter(|i| i.is_active()) {
                if let Some(owner) = item.get_secondary_text() {
                    repos.push(format!("{}/{}", owner, item.text()));
                }
            }
        }
        // Dedupe (case-insensitively, matching the server) and cap at the server's
        // per-query limit so one fetch can't exceed it.
        repos.sort_by_key(|r| r.to_lowercase());
        repos.dedup_by_key(|r| r.to_lowercase());
        const MAX_REPOS: usize = 50;
        repos.truncate(MAX_REPOS);

        if repos.is_empty() {
            // No repos to scope to — nothing to fetch (avoids a guaranteed 400).
            self.pending_remote_repos = None;
            self.cached_remote_tours.clear();
            // A remote overview can no longer be backed by the now-empty cache, so
            // clear it (mirrors after_scope_change) instead of leaving stale markdown.
            if self.right_pane.active_remote_tour_id.is_some() {
                self.right_pane.clear_preview_state(self.workspace.focus_db());
            }
            self.rebuild_tours_panel();
            return;
        }

        // Record the scope so we can discard stale responses if it changes later.
        let scope = repos.join(",");
        self.pending_remote_repos = Some(scope.clone());

        // Spawn background task to fetch tours
        tokio::spawn(async move {
            let opts = codemark_core::sync::ListRemoteToursOptions { server_url, token, repos };

            match codemark_core::sync::list_remote_tours(opts).await {
                Ok(tours) => {
                    let _ = event_handler.send(Event::RemoteToursLoaded(tours, Some(scope)));
                }
                Err(e) => {
                    let _ = event_handler.send(Event::RemoteToursFetchError(e.to_string()));
                }
            }
        });
    }

    /// Start pulling a specific tour from the server by tour_id.
    pub fn start_pull_tour(&mut self, tour_id: String) {
        let user_data_key = format!("remote:{}", tour_id);
        // This exact tour is already being pulled (e.g. a held Enter on its
        // focused overview, or a repeated `p`); ignore the repeat so we don't
        // spawn concurrent network + database sync tasks for the same tour. A
        // pull of a *different* tour is still allowed to proceed. The set (not
        // the spinner list) is the source of truth: the global spinner cleanup
        // can drain a still-running pull's spinner when an overlapping pull
        // finishes, whereas this id is released only by `TourPullFinished`.
        if self.pulling_tour_ids.contains(&tour_id) {
            return;
        }
        // Mark the item as pulling (spinner will be shown on tick)
        self.is_pulling_tour = true;
        self.add_spinner(&user_data_key, self.tab_position(tabs::ContentTab::Tours));

        let db_path = self.db().path().to_path_buf();
        let event_handler = self.event_handler.clone();

        let codemark_dir = match self.db().path().parent() {
            Some(dir) => dir.to_path_buf(),
            None => {
                let _ = event_handler
                    .send(Event::SyncComplete("Failed to get config directory".to_string(), false));
                return;
            }
        };

        let config = Config::load_layered(&codemark_dir);

        let (server_url, token) = match codemark_core::sync::resolve_server_and_token(&config) {
            Ok(result) => result,
            Err(e) => {
                let _ = event_handler
                    .send(Event::SyncComplete(format!("Failed to resolve server: {}", e), false));
                return;
            }
        };

        // Committed to spawning: mark the tour in-flight. Released on completion
        // (success or failure) via `TourPullFinished`. The pre-spawn early
        // returns above never reach here, so they need no release.
        self.pulling_tour_ids.insert(tour_id.clone());
        let finished_tour_id = tour_id.clone();

        tokio::task::spawn_blocking(move || {
            let handle = tokio::runtime::Handle::current();

            let result = handle.block_on(async {
                let db = Database::open(&db_path)?;

                let sync_opts = codemark_core::sync::SyncOptions {
                    collection_id: tour_id,
                    server_url,
                    direction: codemark_core::sync::SyncDirection::Pull,
                    token,
                    visibility: None,
                    title: None,
                    description: None,
                    dry_run: false,
                    save_name: None,
                    db: Some(db),
                    project_root: None,
                    config: None,
                };

                codemark_core::sync::sync(sync_opts).await
            });

            // Release the in-flight guard first, so a follow-up activation of
            // this tour is accepted the moment the pull settles regardless of
            // outcome.
            let _ = event_handler.send(Event::TourPullFinished(finished_tour_id));

            match result {
                Ok(()) => {
                    let _ = event_handler
                        .send(Event::SyncComplete("Tour pulled successfully".to_string(), true));
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let _ = event_handler.send(Event::Tick);
                }
                Err(e) => {
                    let _ = event_handler
                        .send(Event::SyncComplete(format!("Pull failed: {}", e), false));
                }
            }
        });
    }

    /// Rebuild the Tours panel (index 2) from local DB + cached remote tours.
    /// Extract the original remote tour ID from an imported_from_url.
    /// e.g. "http://127.0.0.1:8080/tours/5efea669-..." -> "5efea669-..."
    ///
    /// Normalizes the URL first: strips any `?query`/`#fragment` and trailing
    /// slashes before taking the last path segment, so a saved URL with those
    /// extras still matches the bare tour id used by remote summaries. Returns
    /// `None` when no non-empty segment remains.
    fn extract_remote_tour_id(imported_url: &str) -> Option<&str> {
        imported_url
            .split(['?', '#'])
            .next()
            .unwrap_or(imported_url)
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty())
    }

    fn rebuild_tours_panel(&mut self) {
        let tours_pos = self.tab_position(ContentTab::Tours);
        // Capture the selected item's stable id so it can be re-pinned after the
        // rebuild. `set_items` only restores selection by display text, which can
        // drift to a sibling that shares a title (e.g. a remote tour with the same
        // name as a local one), so the preview would follow the wrong item.
        let prev_selected = self
            .left_pane
            .content_panel
            .get_list_panel_mut(tours_pos)
            .and_then(|p| p.selected().and_then(|i| i.user_data.clone()));

        let mut local_items = Vec::new();
        // Track which remote tour IDs have been pulled locally
        let mut matched_remote_ids = std::collections::HashSet::new();
        // Tours are focus-repo scoped, so key live health by the focus root.
        let focus_root = db_repo_root(self.db());
        let worktrees = worktree_cache::for_db(self.db().path());
        if let Ok(collections) = self.db().list_collections() {
            for (c, count) in collections {
                let is_tour = c.published_at.is_some() || c.imported_from_url.is_some();
                if is_tour {
                    let health = collection_health_status(
                        c.health,
                        self.collection_live_health
                            .get(&health_key(focus_root.as_deref(), &c.id))
                            .copied(),
                    );
                    let branch = c.created_branch.clone().unwrap_or_else(|| "main".to_string());
                    // Show the author (if known) before the branch name.
                    let secondary = match c.created_by.as_deref() {
                        Some(author) if !author.is_empty() => format!("{author} · {branch}"),
                        _ => branch,
                    };
                    let item = PanelItem::new(&c.name)
                        .linked_worktree(worktree_cache::in_linked_worktree(&worktrees, &c))
                        .secondary_text(secondary)
                        .metadata(format!("{count} steps"))
                        .health(health)
                        .checkmark(true)
                        .user_data(c.id.clone());
                    // Track both the local ID and the original remote ID
                    if let Some(ref url) = c.imported_from_url
                        && let Some(remote_id) = Self::extract_remote_tour_id(url)
                    {
                        matched_remote_ids.insert(remote_id.to_string());
                    }
                    matched_remote_ids.insert(c.id);
                    local_items.push(item);
                }
            }
        }

        let remote_items: Vec<PanelItem> = self
            .cached_remote_tours
            .iter()
            .filter(|t| !matched_remote_ids.contains(&t.tour_id))
            .map(|t| {
                let date = t.updated_at.chars().take(10).collect::<String>();
                let secondary = match &t.author {
                    Some(author) if !author.is_empty() => format!("{author} · {date}"),
                    _ => date,
                };
                PanelItem::new(&t.title)
                    .secondary_text(secondary)
                    .health(HealthStatus::Unknown)
                    .user_data(format!("remote:{}", t.tour_id))
            })
            .collect();

        let mut all_items = local_items;
        all_items.extend(remote_items);

        if let Some(panel) = self.left_pane.content_panel.get_list_panel_mut(tours_pos) {
            panel.set_items(all_items);
            // Re-pin the selection by stable user_data so it survives the rebuild
            // (no-op if that item is gone, e.g. a pulled remote tour was removed).
            if let Some(ud) = prev_selected {
                panel.select_by_user_data(&ud);
            }
        }

        // The Tours tab mirrors collection rows, so a rebuild is also the right
        // moment to refresh collection live health (this also covers the refresh
        // path, which calls here, and the pull/sync/remote-load paths that don't).
        self.spawn_collection_health_task();
    }

    /// Refresh all panels from the current active database.
    ///
    /// Rebuilds the content lists from the full DB set, discarding any active
    /// search narrowing. Callers that must not drop the user's live search
    /// (e.g. a terminal refocus) should use [`Self::refresh_all_panels_preserving_search`].
    pub fn refresh_all_panels(&mut self) {
        self.refresh_all_panels_inner(false);
    }

    /// Like [`Self::refresh_all_panels`], but leaves a content panel that is
    /// currently showing search results untouched, so an active search filter
    /// survives the refresh instead of flashing back to the full list.
    pub fn refresh_all_panels_preserving_search(&mut self) {
        self.refresh_all_panels_inner(true);
    }

    /// After a search-preserving refresh, reconcile each content panel showing
    /// search results with the current DB — across *every* search-active panel,
    /// not just the selected tab, since the user may have searched one tab and
    /// switched to another before the terminal regained focus.
    ///
    /// A preserved row references a record captured before focus was lost. If
    /// the CLI changed the DB while unfocused, the originating search is re-run
    /// so renamed/edited rows pick up fresh text and rows that no longer match
    /// (or were deleted) drop out. FTS re-runs synchronously and applies in
    /// place; semantic re-runs on a background task (its membership can't be
    /// recomputed without re-embedding), keeping the preserved rows visible with
    /// a spinner until the fresh set lands. Reconciling preserves selection and
    /// leaves focus untouched, so the narrowed list stays put.
    pub fn reconcile_preserved_search_rows(&mut self) {
        let mut changed = false;
        for tab in [ContentTab::Bookmarks, ContentTab::Collections] {
            // Panels are addressed by display position; `search_contexts` by the
            // tab's stable index. The two differ under a custom `content_tab_order`.
            let idx = self.tab_position(tab);
            let search_active = self
                .left_pane
                .content_panel
                .get_list_panel_mut(idx)
                .is_some_and(|p| p.is_search_active());
            // A semantic user search still running on this tab may have read
            // the old vectors.
            if self.pending_user_search_tab() == Some(tab) {
                if search_active {
                    // Results are already shown: drop the old request so it
                    // can't overwrite them, and reconcile in place below (a
                    // user result would be discarded on an inactive tab).
                    self.active_search_request = self.active_search_request.wrapping_add(1);
                    self.pending_user_search = None;
                } else {
                    // A first search: run it again as one.
                    if let Some((query, SearchMode::Semantic)) =
                        self.search_contexts[tab.index()].clone()
                    {
                        self.reconcile_search_requests.retain(|_, target| *target != idx);
                        self.restart_user_search(tab, query);
                    }
                    continue;
                }
            }
            if !search_active {
                continue;
            }

            match &self.search_contexts[tab.index()] {
                // FTS is cheap to re-run, so refresh the whole result set.
                Some((query, SearchMode::Fts)) => {
                    let query = query.clone();
                    // Re-run the FTS fan-out across every checked repo so the
                    // reconciled set stays multi-repo and each row keeps its tag.
                    let items = match tab {
                        ContentTab::Bookmarks => Self::fts_bookmark_hits(&self.workspace, &query)
                            .map(|hits| {
                                Self::build_bookmark_search_items(
                                    &hits,
                                    &self.bookmark_live_health,
                                    &self.workspace,
                                )
                            }),
                        ContentTab::Collections => {
                            Self::fts_collection_hits(&self.workspace, &query).map(|hits| {
                                Self::build_collection_search_items(
                                    &hits,
                                    &self.collection_live_health,
                                )
                            })
                        }
                        ContentTab::Tours => continue,
                    };
                    if let Ok(items) = items {
                        changed |= self.apply_reconciled_search_items(idx, items);
                    }
                }
                // Semantic membership can't be recomputed without re-embedding
                // the query, so re-run the search on a background task. Results
                // arrive via `SearchResults`/`CollectionSearchResults` and, thanks
                // to the reconcile marker, are applied in place (see
                // `apply_search_results`). The preserved rows stay visible with a
                // spinner until the fresh set lands, so nothing flickers.
                Some((query, SearchMode::Semantic)) => {
                    let query = query.clone();
                    // Its own ID range: bumping `active_search_request` would
                    // drop a user search still running on another tab.
                    self.reconcile_request_seq =
                        self.reconcile_request_seq.wrapping_add(1) | RECONCILE_REQUEST_BASE;
                    let request_id = self.reconcile_request_seq;
                    // A re-run still in flight for this panel from an earlier
                    // reload is superseded: forget its marker so its (older)
                    // result is dropped on arrival instead of overwriting this
                    // one. Re-runs for other panels stay.
                    self.reconcile_search_requests.retain(|_, target| *target != idx);
                    self.reconcile_search_requests.insert(request_id, idx);
                    self.left_pane.search.set_loading(true);
                    match tab {
                        ContentTab::Collections => {
                            self.execute_collection_search(request_id, SearchMode::Semantic, query)
                        }
                        _ => self.execute_bookmark_search(request_id, SearchMode::Semantic, query),
                    }
                    // Applied asynchronously; don't touch `changed`/preview here.
                }
                // No recorded context (shouldn't happen while search-active):
                // fall back to dropping rows whose record no longer exists.
                None => {
                    changed |= self.refresh_search_panel_by_id(idx);
                }
            }
        }

        // Reconciling may have moved the selection off a removed row, so refresh
        // the preview to match what is now selected.
        if changed {
            self.update_content_live_preview();
        }
    }

    /// Replace a content panel's rows with reconciled search results, keeping the
    /// panel flagged as search-active and re-pinning the selection by the row's
    /// `user_data` id. Pinning by id (rather than letting `set_items` restore by
    /// display text) avoids drifting the selection onto a different row that
    /// happens to share a label. Returns whether the panel existed.
    fn apply_reconciled_search_items(&mut self, idx: usize, items: Vec<PanelItem>) -> bool {
        let Some(p) = self.left_pane.content_panel.get_list_panel_mut(idx) else {
            return false;
        };
        let selected_identity = p
            .selected()
            .and_then(|i| i.user_data.clone().map(|id| (id, i.repo_root().map(str::to_string))));
        p.set_search_items(items);
        if let Some((id, repo_root)) = selected_identity {
            p.select_by_identity(&id, repo_root.as_deref());
        }
        true
    }

    /// Rebuild a search-active panel's rows from their current DB records,
    /// dropping rows whose record no longer exists. Unlike a re-run this keeps
    /// the matched set (it can't recompute membership), but it refreshes text and
    /// removes deleted rows — the best available reconcile when a semantic re-run
    /// isn't run or fails. Returns whether the panel existed.
    fn refresh_search_panel_by_id(&mut self, idx: usize) -> bool {
        // Each row carries its owning repo (name + root); resolve each id against
        // that repo's db so a multi-repo result set reconciles correctly. Rows
        // without a tag (shouldn't happen for search rows) fall back to focus.
        let (focus_name, focus_root) = self.focus_repo_tag();
        let rows: Vec<(String, String, String)> = self
            .left_pane
            .content_panel
            .get_list_panel_mut(idx)
            .map(|p| {
                p.all_items()
                    .iter()
                    .filter_map(|i| {
                        i.user_data.clone().map(|id| {
                            (
                                i.repo_name()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| focus_name.clone()),
                                i.repo_root()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| focus_root.clone()),
                                id,
                            )
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let items = if idx == self.tab_position(ContentTab::Collections) {
            let hits: Vec<crate::event::CollectionHit> = rows
                .iter()
                .filter_map(|(repo_name, repo_root, id)| {
                    let db = self.workspace.db_for(Some(repo_root));
                    let collection = db.get_collection_by_id(id).ok().flatten()?;
                    let count = db
                        .list_bookmarks_in_collection(&collection.id)
                        .map(|b| b.len())
                        .unwrap_or(0);
                    Some(crate::event::CollectionHit {
                        repo_name: repo_name.clone(),
                        repo_root: repo_root.clone(),
                        collection,
                        count,
                    })
                })
                .collect();
            Self::build_collection_search_items(&hits, &self.collection_live_health)
        } else {
            let hits: Vec<crate::event::BookmarkHit> = rows
                .iter()
                .filter_map(|(repo_name, repo_root, id)| {
                    let bookmark =
                        self.workspace.db_for(Some(repo_root)).get_bookmark(id).ok().flatten()?;
                    Some(crate::event::BookmarkHit {
                        repo_name: repo_name.clone(),
                        repo_root: repo_root.clone(),
                        bookmark,
                    })
                })
                .collect();
            Self::build_bookmark_search_items(&hits, &self.bookmark_live_health, &self.workspace)
        };

        self.apply_reconciled_search_items(idx, items)
    }

    /// Whether `request_id` is an in-flight reconcile re-run (without consuming
    /// it). Used by the event guard to accept a reconcile result even when a
    /// newer request has advanced `active_search_request`.
    fn is_reconcile_request(&self, request_id: u64) -> bool {
        self.reconcile_search_requests.contains_key(&request_id)
    }

    /// If `request_id` belongs to an in-flight reconcile re-run, remove it and
    /// return the content panel index it targets. Lets the search-result and
    /// error handlers tell a background reconcile apart from a user search and
    /// route it to the right panel.
    fn take_reconcile_target(&mut self, request_id: u64) -> Option<usize> {
        self.reconcile_search_requests.remove(&request_id)
    }

    /// Shared body for the two refresh entry points. When `preserve_search` is
    /// set, a content panel that is displaying search results (non-empty query
    /// and `search_active`) keeps its narrowed items rather than being rebuilt
    /// from the full DB set.
    fn refresh_all_panels_inner(&mut self, preserve_search: bool) {
        // Baseline the external-write markers *before* reading: everything
        // committed so far is about to be shown, and a write landing while the
        // rebuild runs is still caught by the next poll (the CLI commits a
        // bookmark and its collection membership separately). This also
        // covers a repo newly added to the scope.
        self.external_write_seen();

        // 1. Update Context panel Owners (preserving active owner selections)
        let active_owners: Vec<String> = self
            .left_pane
            .context_panel
            .panels
            .get(ContextTab::Owners.index())
            .and_then(|c| match c {
                TabContent::List(p) => Some(p.active_items()),
                _ => None,
            })
            .unwrap_or_default();

        let owner_items = TabbedPanel::build_owner_items(&self.registry);
        if let Some(p) = self.left_pane.context_panel.get_list_panel_mut(ContextTab::Owners.index())
        {
            p.set_items(owner_items);
            // Re-activate previously selected owners
            for owner in &active_owners {
                p.activate_by_user_data(owner);
            }
        }

        // Update Context panel Auth accounts (read-only)
        let auth_items = TabbedPanel::build_auth_account_items(&self.registry);
        if let Some(p) = self.left_pane.context_panel.get_list_panel_mut(ContextTab::Auth.index()) {
            p.set_items(auth_items);
        }

        // Update Context panel Repos (respecting active owner filter)
        if active_owners.is_empty() {
            let repo_items = TabbedPanel::build_repo_items(self.db(), &self.registry);
            if let Some(p) =
                self.left_pane.context_panel.get_list_panel_mut(ContextTab::Repos.index())
            {
                p.set_items(repo_items);
            }
        } else {
            self.update_repos_by_owner();
        }
        // Re-activate every checked repo (build_repo_items only marks the focus
        // repo, so a rebuild would drop the multi-select checkmarks).
        self.restore_active_repos();
        // 2. Update Tags/Branches (in-place)
        self.refresh_tags();

        // 3. Update Bookmarks/Collections/Tours (in-place). When preserving an
        // active search, a panel currently showing search results is left as-is
        // so the narrowed list doesn't flash back to the full set; stale rows are
        // then pruned in place by `reconcile_preserved_search_rows`. The Esc
        // "clear search" path uses the non-preserving refresh, so the full list
        // is rebuilt there regardless of this flag.
        // Bookmarks and Collections merge across every checked repo (with a repo
        // tag on each row, and the repo name surfaced when multiple are checked).
        let (collections, bookmarks) = crate::browser::tabbed_panel::build_merged_content(
            self.workspace.dbs(),
            &self.collection_live_health,
            &self.bookmark_live_health,
        );
        // Tours stay scoped to the focus repo (re-merged with cached remote rows
        // by `rebuild_tours_panel` below).
        let focus_root = db_repo_root(self.db());
        let (tours, _, _) = TabbedPanel::build_content_items(
            self.db(),
            &self.collection_live_health,
            &self.bookmark_live_health,
            focus_root.as_deref(),
        );
        let (bookmarks_pos, collections_pos, tours_pos) = (
            self.tab_position(ContentTab::Bookmarks),
            self.tab_position(ContentTab::Collections),
            self.tab_position(ContentTab::Tours),
        );
        if let Some(p) = self.left_pane.content_panel.get_list_panel_mut(bookmarks_pos)
            && !(preserve_search && p.is_search_active())
        {
            p.set_items(bookmarks);
        }
        if let Some(p) = self.left_pane.content_panel.get_list_panel_mut(collections_pos)
            && !(preserve_search && p.is_search_active())
        {
            p.set_items(collections);
        }
        if let Some(p) = self.left_pane.content_panel.get_list_panel_mut(tours_pos) {
            p.set_items(tours);
        }

        // 3a. The Tours tab is a hybrid of local tours and cached remote tours;
        // build_content_items only knows the DB-local rows, so re-merge the cached
        // remote rows or they would vanish until the next fetch.
        self.rebuild_tours_panel();

        // 3b. Hide the Tours tab unless the user is logged in (it only holds
        // remote tours, which are meaningless without a sync server).
        self.update_tours_tab_visibility();

        // 3c. Spawn background live health resolution for all bookmarks across
        // every checked repo (each batch tagged with its repo root so the caches
        // don't collide on shared ids). With a tag/branch filter checked,
        // rebuild the content lists narrowed by it instead (it spawns the
        // health resolution for the filtered set itself).
        // (Tours are left as the filter path builds them, like a manual filter
        // toggle: re-merging the cached remote rows would undo the filter.)
        if self.has_active_tag_or_branch_filter() {
            self.update_tours_collections_inner(preserve_search);
        } else {
            self.spawn_live_health_all_repos();
        }

        // 4. Update Step previews (Right Pane) using live resolution. Bookmark
        // creation mode owns the right pane (its file preview); leaving it
        // refreshes again to reopen what browse mode showed.
        if self.finder.is_some() {
            return;
        }
        let current_step = self.right_pane.pager_current;
        // Restore the active preview from its own repo (tracked when it was
        // loaded); `None` falls back to the focused repo.
        let active_root = self.right_pane.active_repo_root.clone();
        let overview_id = self
            .right_pane
            .active_collection_id
            .clone()
            .filter(|_| self.right_pane.overview_active);
        if let Some(collection_id) = overview_id {
            // A collection overview was showing (not yet entered). It also sets
            // `active_tour_name`, so without this branch a refresh — e.g. the
            // `FocusGained` from clicking back into the terminal — would enter
            // the collection's steps and yank the overview (and its focused
            // link) out from under the user.
            // A pull re-imports a collection under a fresh id; follow it to
            // the replacement imported from the same source.
            let db = self.workspace.db_for(active_root.as_deref());
            let collection_id = match (
                db.get_collection_by_id(&collection_id),
                self.right_pane.active_collection_source.as_deref(),
            ) {
                (Ok(None), Some(source)) => db
                    .list_collections()
                    .ok()
                    .and_then(|cols| {
                        cols.into_iter()
                            .find(|(c, _)| c.imported_from_url.as_deref() == Some(source))
                    })
                    .map_or(collection_id, |(c, _)| c.id),
                _ => collection_id,
            };
            tracing::debug!(target: "codemark::ui", %collection_id, "refresh keeps collection overview");
            self.load_collection_overview_live(&collection_id, active_root.as_deref());
        } else if let Some(tour_name) = self.right_pane.active_tour_name.clone() {
            // Reopen on the current step, resolved live, so the preview keeps
            // the user's cursor and scroll instead of flashing step 1 and a
            // range-less placeholder first.
            self.right_pane.load_tour_live_at(
                self.workspace.db_for(active_root.as_deref()),
                &tour_name,
                &mut self.session_cache,
                current_step,
            );
            // Only the current step was resolved live; resolve the rest off the
            // UI thread.
            self.spawn_collection_live_resolve();
        } else if let Some(bm_id) = self.right_pane.active_bookmark_id.clone() {
            self.right_pane.load_bookmark_live(
                self.workspace.db_for(active_root.as_deref()),
                &bm_id,
                &mut self.session_cache,
            );
        } else if let Some(remote_id) = self.right_pane.active_remote_tour_id.clone() {
            // A remote tour overview was showing. If it has since been pulled
            // (a local collection imported from this remote id now exists), the
            // Tours list shows the local row, so translate the preview to that
            // local tour instead of re-rendering stale server metadata.
            let pulled_local = self.db().list_collections().ok().and_then(|cols| {
                cols.into_iter()
                    .find(|(c, _)| {
                        c.imported_from_url
                            .as_deref()
                            .and_then(Self::extract_remote_tour_id)
                            .is_some_and(|rid| rid == remote_id)
                    })
                    .map(|(c, _)| c.id)
            });
            if let Some(local_id) = pulled_local {
                // load_collection_overview clears active_remote_tour_id.
                self.load_collection_overview_live(&local_id, None);
                // The remote:<id> row is gone, so move the Tours selection to the
                // pulled local collection — otherwise the list could stay on a
                // same-titled sibling while the right pane shows the pulled tour.
                if let Some(panel) = self.left_pane.content_panel.get_list_panel_mut(tours_pos) {
                    panel.select_by_user_data(&local_id);
                }
            } else {
                // Otherwise re-render from the cached summary. If the summary is
                // gone (cache cleared, or a reload omitted this tour), clear the
                // preview rather than leaving stale remote markdown or rendering
                // unrelated local content under the same selection.
                match self.cached_remote_tours.iter().find(|t| t.tour_id == remote_id).cloned() {
                    Some(tour) => {
                        self.right_pane.load_tour_overview(&tour);
                        // `rebuild_tours_panel` restores the list selection by item
                        // text, which can drift from the right pane (e.g. a remote
                        // tour sharing a title with a local one, or a reorder).
                        // Re-pin the Tours selection to this remote id so the next
                        // keypress doesn't jump the preview to a different item.
                        if let Some(panel) =
                            self.left_pane.content_panel.get_list_panel_mut(tours_pos)
                        {
                            panel.select_by_user_data(&format!("remote:{remote_id}"));
                        }
                    }
                    None => self.right_pane.clear_preview_state(self.workspace.focus_db()),
                }
            }
        } else if let Some((first_tour, _)) =
            self.db().list_collections().ok().and_then(|c| c.into_iter().next())
        {
            // Default to the first tour only if nothing was active.
            self.right_pane.load_tour_live(
                self.workspace.focus_db(),
                &first_tour.name,
                &mut self.session_cache,
            );
            self.spawn_collection_live_resolve();
        } else {
            // Nothing to show — clear the *whole* preview (steps and any overview)
            // so a stale remote/collection overview doesn't linger, e.g. after
            // switching to a repo with no collections.
            self.right_pane.clear_preview_state(self.workspace.focus_db());
        }
    }

    /// Refresh tags in Filters panel based on the active tab in Content panel.
    pub fn refresh_tags(&mut self) {
        let active_tab = self.active_content_tab().unwrap_or(ContentTab::Bookmarks);
        let (tags, branches) = TabbedPanel::build_tags_branches_items(
            self.workspace.dbs().map(|(_, db)| db),
            active_tab,
        );
        // Rebuilding the rows drops their checkmarks; re-check the tags and
        // branches the user had selected so a refresh (an external write, a
        // terminal refocus) doesn't silently widen the filtered view.
        for (idx, items) in [(0, tags), (1, branches)] {
            if let Some(p) = self.left_pane.filters_panel.get_list_panel_mut(idx) {
                let checked = p.active_items();
                p.set_items(items);
                for value in &checked {
                    p.activate_by_user_data(value);
                }
            }
        }
        // Bookmarks have no associated branch, so hide Filters panel's Branches tab
        // when they are active; only Collections and Tours carry a branch.
        self.left_pane.filters_panel.sync_branches_tab_visibility(active_tab);
    }

    /// Get the current focus area.
    pub fn focus(&self) -> FocusArea {
        self.focus
    }

    /// The Content panel tab currently on screen.
    ///
    /// Exposed so tests and callers can assert on the active tab by identity
    /// rather than by display position, which `[tui].content_tab_order` can change.
    pub fn content_tab(&self) -> Option<ContentTab> {
        self.active_content_tab()
    }

    /// Number of `]` presses that move the Content panel from the active tab to
    /// `target`, wrapping within the currently visible tabs.
    ///
    /// Lets callers reach a tab by identity under any configured
    /// [`ContentTabOrder`] while still driving the real keybinding path (rather
    /// than setting the selection directly and skipping the tab-change side
    /// effects). Returns 0 if `target` is already active or is hidden.
    pub fn content_tab_steps_to(&self, target: ContentTab) -> usize {
        let visible = self.left_pane.content_panel.tabs.visible_len();
        let target_pos = self.tab_position(target);
        if visible == 0 || target_pos >= visible {
            return 0;
        }
        let current = self.left_pane.content_panel.tabs.selected_index();
        (target_pos + visible - current) % visible
    }

    /// Open the collection named `name` as if the user had selected it on the
    /// Collections tab and pressed Enter: the Content panel switches to
    /// Collections, the row is selected, and the right pane enters the
    /// collection's steps with focus on the preview.
    ///
    /// Used by `codemark tui --collection <name>`. Returns a user-facing error
    /// when no collection by that name exists in the focused repo.
    pub fn open_collection(&mut self, name: &str) -> Result<(), String> {
        let collection = self
            .db()
            .get_collection_by_name(name)
            .map_err(|e| format!("Could not look up collection '{name}': {e}"))?
            .ok_or_else(|| format!("No collection named '{name}'"))?;

        let position = self.tab_position(ContentTab::Collections);
        self.left_pane.content_panel.tabs.set_selected(position);
        if self.active_content_tab() != Some(ContentTab::Collections) {
            return Err("The Collections tab is not available".to_string());
        }
        // Mirror the side effects of a keyboard tab switch: Filters panel
        // contents and the steps tab label depend on the active Content tab.
        self.refresh_tags();
        self.sync_steps_tab_label();

        let selected = self
            .left_pane
            .content_panel
            .active_panel_mut()
            .is_some_and(|panel| panel.select_by_user_data(&collection.id));
        if !selected {
            return Err(format!("Collection '{name}' is not listed"));
        }

        self.set_focus(FocusArea::ContentPanel);
        match self.activate_content_selection() {
            Some(true) => {
                tracing::debug!(
                    target: "codemark::ui",
                    collection = %name,
                    id = %collection.id,
                    "opened collection from startup option"
                );
                Ok(())
            }
            _ => Err(format!("Could not open collection '{name}'")),
        }
    }

    /// Arrange the panes in a named [`StartupLayout`].
    ///
    /// Each layout is one of the states reachable with `+`/`-`, so this only
    /// sets focus and the pane-size modes — never a geometry the keybindings
    /// can't produce. Focus is set first because
    /// [`update_focus_state`](Self::update_focus_state) resets the size modes
    /// of whichever side loses focus.
    pub fn apply_layout(&mut self, layout: crate::startup::StartupLayout) {
        use crate::startup::StartupLayout;

        match layout {
            StartupLayout::Default => {
                self.left_pane_size = LeftPaneSize::Regular;
                self.right_pane_size = RightPaneSize::Regular;
                self.details_pane_size = DetailsPaneSize::Regular;
                self.left_pane.set_resize_mode(self.left_pane_size);
            }
            StartupLayout::List => {
                // Always land on the content list: an empty database starts
                // focused on the repo picker, which would otherwise be the
                // pane widened here. Skip the preview refresh so a collection
                // opened by `--collection` keeps its steps instead of being
                // swapped back to the overview.
                self.focus = FocusArea::ContentPanel;
                self.update_focus_state_with(false);
                self.left_pane_size = LeftPaneSize::Full;
                self.left_pane.set_resize_mode(self.left_pane_size);
                self.left_pane.set_focused_area(self.focus);
            }
            StartupLayout::Preview | StartupLayout::Code => {
                self.set_focus(FocusArea::Main);
                self.right_pane.focus_steps();
                self.details_pane_size = DetailsPaneSize::Regular;
                self.right_pane_size = if layout == StartupLayout::Code {
                    RightPaneSize::PreviewOnly
                } else {
                    RightPaneSize::Full
                };
            }
            StartupLayout::Details => {
                self.set_focus(FocusArea::Main);
                self.right_pane.focus_details();
                self.right_pane_size = RightPaneSize::Regular;
                // The details pane is hidden on a collection overview, in which
                // case `focus_details` keeps focus on the overview; fall back to
                // the full-width preview rather than an empty details screen.
                if self.right_pane.focused == RightPaneFocus::Details {
                    self.details_pane_size = DetailsPaneSize::Full;
                } else {
                    self.right_pane_size = RightPaneSize::Full;
                }
            }
        }
        tracing::debug!(
            target: "codemark::ui",
            %layout,
            focus = ?self.focus,
            left = ?self.left_pane_size,
            right = ?self.right_pane_size,
            details = ?self.details_pane_size,
            "applied startup layout"
        );
    }

    /// Current pane-size modes `(left, right, details)`. Exposed for tests.
    #[cfg(test)]
    pub(crate) fn pane_sizes(&self) -> (LeftPaneSize, RightPaneSize, DetailsPaneSize) {
        (self.left_pane_size, self.right_pane_size, self.details_pane_size)
    }

    /// Drain the tab-change flags from every tabbed panel, returning the
    /// filter-target key ("panel1"/"panel2"/"panel3"/"main") of each pane whose
    /// active tab changed during the last handled event.
    ///
    /// Filters are pane-scoped (one query per pane, applied to the active tab),
    /// so the event loop clears these panes' stored filters to keep the filter
    /// from carrying over to the newly active tab.
    pub fn take_filter_targets_to_clear(&self) -> Vec<&'static str> {
        let mut targets = Vec::new();
        if self.left_pane.context_panel.take_tab_changed() {
            targets.push("panel1");
        }
        if self.left_pane.filters_panel.take_tab_changed() {
            targets.push("panel2");
        }
        if self.left_pane.content_panel.take_tab_changed() {
            targets.push("panel3");
        }
        if self.right_pane.steps.take_tab_changed() {
            targets.push("main");
        }
        targets
    }

    /// Get current filters/metadata for the status bar.
    pub fn get_status_metadata(&self) -> Line<'_> {
        // List every checked repo's display name, so a multi-repo selection
        // shows all of them instead of just the focused one.
        let repo_label = self
            .workspace
            .dbs()
            .map(|(root, db)| {
                db.get_repo_by_root(&root.to_string_lossy())
                    .ok()
                    .flatten()
                    .map(|r| r.repo_name)
                    .unwrap_or_else(|| tabbed_panel::repo_display_name(root))
            })
            .collect::<Vec<_>>()
            .join(", ");

        let active_branches = self
            .left_pane
            .filters_panel
            .panels
            .get(1)
            .and_then(|c| match c {
                TabContent::List(p) => Some(p.active_items()),
                _ => None,
            })
            .unwrap_or_default();

        let repo_prefix = if self.workspace.is_multi() { "Repos: " } else { "Repo: " };
        let mut spans = vec![
            Span::styled(repo_prefix, Style::default().fg(crate::theme::palette().dim)),
            Span::styled(repo_label, Style::default().fg(crate::theme::palette().accent)),
        ];

        if !active_branches.is_empty() {
            spans.push(Span::styled(" | ", Style::default().fg(crate::theme::palette().gray)));
            spans.push(Span::styled("Branch: ", Style::default().fg(crate::theme::palette().dim)));
            spans.push(Span::styled(
                active_branches.join(", "),
                Style::default().fg(crate::theme::palette().warning),
            ));
        }

        spans.push(Span::styled(" | ", Style::default().fg(crate::theme::palette().gray)));
        spans.push(Span::styled(
            format!("\u{f0031} v{}", env!("CARGO_PKG_VERSION")),
            Style::default().fg(crate::theme::palette().emphasis).bold(),
        ));

        Line::from(spans)
    }

    /// Open the currently selected bookmark or tour step in the editor.
    pub fn open_in_editor(&mut self) {
        // The Context panel lists repos, not code: `o` opens the selected repo
        // (Repos tab) and is a no-op on the other tabs rather than falling
        // through to the right pane's step.
        if self.focus == FocusArea::ContextPanel {
            if ContextTab::from_index(self.left_pane.context_panel.tabs.selected_index())
                == Some(ContextTab::Repos)
            {
                self.open_selected_repo();
            }
            return;
        }

        // Special handling for ContentPanel bookmarks: open directly without StepData
        if self.focus == FocusArea::ContentPanel
            && let Some(bookmark) = self
                .left_pane
                .content_panel
                .active_panel_mut()
                .and_then(|panel| panel.selected())
                .and_then(|item| {
                    // Get the bookmark ID from user_data
                    let bookmark_id = item.user_data.as_ref()?;
                    // Get the bookmark (flatten Result<Option<Bookmark>>)
                    self.workspace.focus_db().get_bookmark(bookmark_id).ok().flatten()
                })
        {
            self.open_bookmark_in_editor(bookmark);
            return;
        }

        // Default: get step from the right pane (Main)
        let Some(step) = self.right_pane.steps_data.get(self.right_pane.pager_current) else {
            return;
        };

        let Some(codemark_dir) = self.db().path().parent() else {
            return;
        };
        let config = Config::load_layered(codemark_dir);

        let extension = std::path::Path::new(&step.file_path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        // StepData already has resolved absolute path and line numbers (0-indexed)
        let line_start = step.line_number + 1;
        let line_end = step.line_end.map(|e| e + 1).unwrap_or(line_start);

        tracing::debug!(
            target: "codemark::shell",
            file_path = %step.file_path,
            line_start = line_start,
            line_end = line_end,
            "open_in_editor: building editor command"
        );

        if let Some(cmd) = config.open.build_editor_command(
            &step.file_path,
            extension,
            line_start,
            line_end,
            &step.bookmark.id,
        ) {
            tracing::debug!(
                target: "codemark::shell",
                program = %cmd.program,
                args = ?cmd.args,
                should_wait = cmd.should_wait,
                "open_in_editor: pending command set"
            );

            self.pending_command = Some(ExternalCommand {
                program: cmd.program,
                args: cmd.args,
                should_wait: cmd.should_wait,
                cwd: cmd.cwd,
            });
        }
    }

    /// Open the repo selected on the Repos tab with `[open] repo` (or `$EDITOR`).
    fn open_selected_repo(&mut self) {
        let Some(root) = self
            .left_pane
            .context_panel
            .active_panel_mut()
            .and_then(|panel| panel.selected())
            .and_then(|item| item.user_data.clone())
        else {
            return;
        };

        // Global config only: `open.repo` is global-only (see `Config::merge`),
        // and skipping the selected repo's own config keeps it from steering the
        // opener (e.g. via `editor_types`) or printing a parse warning over the
        // dashboard when it's malformed.
        let config = Config::load_global();

        match config.open.build_repo_command(&root) {
            Some(cmd) => {
                tracing::debug!(
                    target: "codemark::shell",
                    repo_root = %root,
                    program = %cmd.program,
                    args = ?cmd.args,
                    should_wait = cmd.should_wait,
                    "open_selected_repo: pending command set"
                );
                self.pending_command = Some(ExternalCommand {
                    program: cmd.program,
                    args: cmd.args,
                    should_wait: cmd.should_wait,
                    cwd: cmd.cwd,
                });
            }
            None => {
                tracing::warn!(
                    target: "codemark::shell",
                    repo_root = %root,
                    "open_selected_repo: repo command failed to tokenize"
                );
                self.pending_notification = Some(HealNotification {
                    message: "Invalid [open] repo command".to_string(),
                    success: false,
                });
            }
        }
    }

    /// Open a bookmark directly in the editor (used for ContentPanel bookmarks).
    fn open_bookmark_in_editor(&mut self, bookmark: Bookmark) {
        let Some(codemark_dir) = self.db().path().parent() else {
            return;
        };
        let config = Config::load_layered(codemark_dir);

        // Resolve the file path and line range from the bookmark's latest resolution
        let (relative_path, line_start, line_end) = if let Some(resolution) =
            self.db().list_resolutions(&bookmark.id, 1).ok().and_then(|mut v| v.pop())
        {
            tracing::debug!(
                target: "codemark::shell",
                bookmark_id = %bookmark.id,
                resolution_id = %resolution.id,
                line_range = ?resolution.line_range,
                file_path = ?resolution.file_path,
                "open_bookmark_in_editor: found resolution"
            );
            let rel_path =
                resolution.file_path.clone().unwrap_or_else(|| bookmark.file_path.clone());
            // line_range is stored as "start-end" (1-indexed) by heal.rs
            let (start, end) = resolution
                .line_range
                .and_then(|r| {
                    let (s_str, e_str) = r.split_once('-')?;
                    let s = s_str.trim().parse::<usize>().ok()?;
                    let e = e_str.trim().parse::<usize>().ok()?;
                    Some((s, e))
                })
                .unwrap_or((1, 1));
            (rel_path, start, end)
        } else {
            // Fallback to bookmark file path (use 1-indexed line 1 as a safe default)
            (bookmark.file_path.clone(), 1, 1)
        };

        // Resolve relative path to absolute path
        // Open the copy the preview shows: the worktree of a collection
        // holding the bookmark, if any (see `Worktrees::checkout_for_bookmark`).
        let checkout = {
            let db = self.workspace.focus_db();
            self.right_pane.checkout_for_bookmark(db, &bookmark.id)
        };
        let absolute_path = match checkout.path_of(&relative_path, self.db().path()) {
            Ok(p) => p.to_string_lossy().to_string(),
            Err(_) => {
                tracing::warn!(
                    target: "codemark::shell",
                    relative_path = %relative_path,
                    "open_bookmark_in_editor: failed to resolve absolute path"
                );
                return;
            }
        };

        let extension =
            std::path::Path::new(&relative_path).extension().and_then(|e| e.to_str()).unwrap_or("");

        // line_start/line_end are already 1-indexed from the stored resolution format
        tracing::debug!(
            target: "codemark::shell",
            absolute_path = %absolute_path,
            line_start = line_start,
            line_end = line_end,
            "open_bookmark_in_editor: building editor command"
        );

        if let Some(cmd) = config.open.build_editor_command(
            &absolute_path,
            extension,
            line_start,
            line_end,
            &bookmark.id,
        ) {
            tracing::debug!(
                target: "codemark::shell",
                program = %cmd.program,
                args = ?cmd.args,
                should_wait = cmd.should_wait,
                "open_bookmark_in_editor: pending command set"
            );

            self.pending_command = Some(ExternalCommand {
                program: cmd.program,
                args: cmd.args,
                should_wait: cmd.should_wait,
                cwd: cmd.cwd,
            });
        }
    }

    /// Apply a filter to the currently focused panel.
    pub fn apply_filter(&mut self, query: &str) {
        let target_focus = if self.focus == FocusArea::Filter {
            match self.previous_focus {
                Some(FocusArea::ContextPanel) => FocusArea::ContextPanel,
                Some(FocusArea::FiltersPanel) => FocusArea::FiltersPanel,
                Some(FocusArea::ContentPanel) => FocusArea::ContentPanel,
                Some(FocusArea::Main) => FocusArea::Main,
                // Search focus filters ContextPanel (consistent with main.rs filter_target logic)
                Some(FocusArea::Search) => FocusArea::ContextPanel,
                // Filter focus with no previous focus defaults to ContentPanel
                Some(FocusArea::Filter) | None => FocusArea::ContentPanel,
            }
        } else {
            self.focus
        };

        match target_focus {
            FocusArea::ContextPanel => {
                if let Some(panel) = self.left_pane.context_panel.active_panel_mut() {
                    panel.set_filter(query);
                }
            }
            FocusArea::FiltersPanel => {
                if let Some(panel) = self.left_pane.filters_panel.active_panel_mut() {
                    panel.set_filter(query);
                }
            }
            // The Files list is narrowed by the file filter, not `/`; the
            // Content list's own filter waits, hidden, for browse mode.
            FocusArea::ContentPanel if self.left_pane.is_creating() => {}
            FocusArea::ContentPanel => {
                if let Some(panel) = self.left_pane.content_panel.active_panel_mut() {
                    panel.set_filter(query);
                }
            }
            // The right pane holds previews, not lists: `/` searches them
            // vim-style (highlight, `n` / `N`) instead of narrowing.
            FocusArea::Main => self.right_pane.apply_search(query),
            _ => {}
        }
    }

    /// Update the Tours/Collections/Bookmarks panel based on active filters (tags/branches).
    fn update_tours_collections(&mut self) {
        self.update_tours_collections_inner(false);
    }

    /// Whether any tag filter, or a branch filter that applies to the active
    /// tab, is checked.
    fn has_active_tag_or_branch_filter(&self) -> bool {
        let applies = if self.branch_filter_applies() { 2 } else { 1 };
        self.left_pane.filters_panel.panels.iter().take(applies).any(|c| match c {
            TabContent::List(p) => p.active_item_count() > 0,
            _ => false,
        })
    }

    /// Branch filters apply to Collections and Tours only: bookmarks have no
    /// branch, and the Bookmarks tab hides the Branches filter.
    fn branch_filter_applies(&self) -> bool {
        self.active_content_tab() != Some(ContentTab::Bookmarks)
    }

    /// Body of [`Self::update_tours_collections`]. With `preserve_search`, a
    /// panel showing search results keeps them (see
    /// [`Self::refresh_all_panels_preserving_search`]).
    fn update_tours_collections_inner(&mut self, preserve_search: bool) {
        let active_tags = self
            .left_pane
            .filters_panel
            .panels
            .first()
            .and_then(|c| match c {
                TabContent::List(p) => Some(p.active_items()),
                _ => None,
            })
            .unwrap_or_default();

        // Bookmarks carry no branch and the Bookmarks tab hides Branches, so
        // a branch checked on another tab must not filter them all out.
        let active_branches = if self.branch_filter_applies() {
            self.left_pane
                .filters_panel
                .panels
                .get(1)
                .and_then(|c| match c {
                    TabContent::List(p) => Some(p.active_items()),
                    _ => None,
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let dbs: Vec<_> = self.workspace.dbs().collect();
        let multi = dbs.len() > 1;

        let mut collection_items = Vec::new();
        let mut tour_items = Vec::new();
        let mut bookmark_items = Vec::new();
        // Filtered bookmarks per repo, so each health pass resolves against
        // its own repo and tags its results with that repo's root.
        let mut filtered_by_repo = Vec::new();

        for (root, db) in dbs {
            let repo_name = tabbed_panel::repo_display_name(root);
            let root_key = root.to_string_lossy().into_owned();
            let worktrees = worktree_cache::for_db(db.path());

            // 1. Update Tours/Collections
            if let Ok(collections) = db.list_collections() {
                for (c, count) in collections {
                    // Filter by branch if any are active
                    let branch_match = active_branches.is_empty()
                        || c.created_branch.as_ref().is_some_and(|b| active_branches.contains(b));

                    // Filter by tags if any are active
                    let tag_match = active_tags.is_empty() || {
                        if let Ok(c_tags) = db.list_tags_for_collection(&c.id) {
                            c_tags.iter().any(|t| active_tags.contains(&t.tag))
                        } else {
                            false
                        }
                    };

                    if branch_match && tag_match {
                        let health = collection_health_status(
                            c.health,
                            self.collection_live_health
                                .get(&health_key(Some(&root_key), &c.id))
                                .copied(),
                        );

                        let is_published = c.published_at.is_some();
                        let is_tour = is_published || c.imported_from_url.is_some();
                        let linked = worktree_cache::in_linked_worktree(&worktrees, &c);
                        let branch = c.created_branch.unwrap_or_else(|| "main".to_string());
                        let mut item = PanelItem::new(&c.name)
                            .linked_worktree(linked)
                            .secondary_text(&branch)
                            .metadata(format!("{count} steps"))
                            .health(health)
                            .published(is_published)
                            .user_data(c.id.clone());

                        if multi {
                            item = item.repo(&repo_name, &root_key);
                        }

                        collection_items.push(item);
                        if is_tour {
                            // Tours are strictly single-repo, no multi-tag needed
                            let tour_item = PanelItem::new(c.name)
                                .linked_worktree(linked)
                                .secondary_text(branch)
                                .metadata(format!("{count} steps"))
                                .health(health)
                                .checkmark(true)
                                .user_data(c.id);
                            tour_items.push(tour_item);
                        }
                    }
                }
            }

            // 2. Update Bookmarks
            let membership = tabbed_panel::membership_counts_or_log(db);
            if let Ok(bookmarks) = db.list_bookmarks(&BookmarkFilter::default()) {
                let filtered_bookmarks: Vec<_> = bookmarks
                    .into_iter()
                    .filter(|bm| {
                        let branch_match = active_branches.is_empty();
                        let tag_match = active_tags.is_empty()
                            || bm.tags.iter().any(|t| active_tags.contains(t));
                        branch_match && tag_match
                    })
                    .collect();

                let filtered_items: Vec<PanelItem> = filtered_bookmarks
                    .iter()
                    .map(|bm| {
                        let summary_info = bm
                            .language
                            .parse::<codemark_core::parser::languages::Language>()
                            .ok()
                            .and_then(|lang| {
                                codemark_core::query::summarizer::summarize_query(
                                    &bm.query,
                                    Some(lang),
                                )
                                .ok()
                            });
                        let summary = summary_info
                            .as_ref()
                            .map(|s| s.short_display())
                            .unwrap_or_else(|| bm.query.clone());
                        let icon = summary_info
                            .as_ref()
                            .map(|s| codemark_core::query::classifier::get_node_icon(&s.label))
                            .unwrap_or("");
                        let short_path = shorten_path(&bm.file_path, 25);

                        // Seed the dot from the live-health cache
                        let health = self
                            .bookmark_live_health
                            .get(&health_key(Some(&root_key), &bm.id))
                            .copied()
                            .unwrap_or(HealthStatus::Unknown);
                        let mut item = PanelItem::new(&short_path)
                            .metadata(bm.created_by.clone().unwrap_or_default())
                            .health(health)
                            .icon(icon)
                            .user_data(bm.id.clone());

                        if !summary.is_empty() {
                            item = item.emphasis(summary);
                        }
                        if multi {
                            item = item.repo(&repo_name, &root_key);
                        }
                        tabbed_panel::mark_orphan(item, membership.as_ref(), &bm.id)
                    })
                    .collect();

                bookmark_items.extend(filtered_items);
                filtered_by_repo.push((
                    db_repo_root(db),
                    db.path().to_path_buf(),
                    filtered_bookmarks,
                ));
            }
        }

        for (tab, items) in [
            (ContentTab::Tours, tour_items),
            (ContentTab::Collections, collection_items),
            (ContentTab::Bookmarks, bookmark_items),
        ] {
            let pos = self.tab_position(tab);
            if let Some(TabContent::List(p)) = self.left_pane.content_panel.panels.get_mut(pos)
                && !(preserve_search && p.is_search_active())
            {
                p.set_items(items);
            }
        }
        // Spawn background live health resolution for the filtered bookmarks,
        // one pass per repo (like `spawn_live_health_all_repos`).
        for (repo_root, db_path, bookmarks) in filtered_by_repo {
            self.spawn_live_health_task_for(repo_root, db_path, bookmarks);
        }

        // A tag/branch toggle rebuilds the collection rows from the (cached) live
        // health; refresh the cache so newly-relevant collections are current.
        self.spawn_collection_health_task();
    }

    /// Re-activate every checked repo in the Repos panel after a rebuild.
    ///
    /// `build_repo_items` marks only the focus repo `.active(true)`, so a panel
    /// rebuild via `set_items` wipes the multi-select state of every other
    /// checked repo. This restores the checkmarks from the workspace's checked
    /// roots so every in-scope repo shows its checkmark.
    fn restore_active_repos(&mut self) {
        let checked_roots: Vec<String> =
            self.workspace.dbs().map(|(root, _)| root.to_string_lossy().into_owned()).collect();
        if let Some(p) = self.left_pane.context_panel.get_list_panel_mut(ContextTab::Repos.index())
        {
            for root in &checked_roots {
                p.activate_by_user_data(root);
            }
        }
    }

    ///
    /// Follows the same pattern as `update_tours_collections()`:
    /// reads active owners from the Owners panel, re-queries repos from the registry,
    /// and filters to only show repos matching the selected owners.
    fn update_repos_by_owner(&mut self) {
        let active_owners = self
            .left_pane
            .context_panel
            .panels
            .get(ContextTab::Owners.index())
            .and_then(|c| match c {
                TabContent::List(p) => Some(p.active_items()),
                _ => None,
            })
            .unwrap_or_default();

        let repo_items = if active_owners.is_empty() {
            // No filter — show all repos
            TabbedPanel::build_repo_items(self.db(), &self.registry)
        } else {
            // Filter repos by selected owners
            TabbedPanel::build_repo_items(self.db(), &self.registry)
                .into_iter()
                .filter(|item| {
                    item.get_secondary_text()
                        .is_some_and(|owner| active_owners.iter().any(|o| o == owner))
                })
                .collect()
        };

        if let Some(p) = self.left_pane.context_panel.get_list_panel_mut(ContextTab::Repos.index())
        {
            p.set_items(repo_items);
        }
        self.restore_active_repos();
    }

    /// Set the focus area.
    /// Current left pane size mode. Exposed for tests.
    #[cfg(test)]
    pub(crate) fn left_pane_size(&self) -> LeftPaneSize {
        self.left_pane_size
    }

    /// Set the left pane size mode directly. Exposed for tests.
    #[cfg(test)]
    pub(crate) fn set_left_pane_size(&mut self, size: LeftPaneSize) {
        self.left_pane_size = size;
        self.left_pane.set_resize_mode(size);
    }

    pub fn set_focus(&mut self, focus: FocusArea) {
        // If we're in filter mode, we don't allow changing focus visually
        // but we allow updating what we'll restore to when exiting filter mode.
        if self.focus == FocusArea::Filter {
            if focus != FocusArea::Filter && focus != FocusArea::Search {
                self.previous_focus = Some(focus);
            }
            return;
        }

        self.focus = focus;
        self.update_focus_state();
    }

    /// Clear the previews' `/` search. Esc in the `/` bar cancels it, but
    /// a click while typing can move the focus the bar returns to, and the
    /// per-frame filter then goes to that panel, not to the preview.
    pub fn clear_preview_search(&mut self) {
        self.right_pane.apply_search("");
    }

    /// Enter filter mode, saving the current focus and clearing it.
    ///
    /// This should be called when the user presses `/` to enter filtering mode.
    /// It saves the current focus area so it can be restored later, and clears
    /// focus to prevent keybindings from interfering with typing.
    pub fn enter_filter_mode(&mut self) {
        // Only save previous focus if it's not already Filter focus
        if self.focus != FocusArea::Filter {
            self.previous_focus = Some(self.focus);
        }
        self.focus = FocusArea::Filter;
        self.update_focus_state();
    }

    /// Exit filter mode, restoring the previous focus.
    ///
    /// This should be called when the user presses ESC or Enter to exit filtering mode.
    /// It restores the focus to the area that was focused before entering filter mode.
    pub fn exit_filter_mode(&mut self) {
        let prev = self.previous_focus.take();
        match prev {
            Some(FocusArea::Filter) | None => {
                // Filter focus with no previous focus defaults to ContentPanel
                self.focus = FocusArea::ContentPanel;
            }
            Some(f) => {
                // Restore the previous focus (including Search, which is a valid focus area)
                self.focus = f;
            }
        }
        self.update_focus_state();
    }

    /// Check if keybindings should be handled.
    ///
    /// Returns false when in filter mode (previous_focus is Some), preventing
    /// keybindings from interfering with typing in the filter input.
    fn should_handle_keybindings(&self) -> bool {
        self.previous_focus.is_none()
    }

    /// Whether the bookmark code preview (Steps pane, code tab) has focus, the
    /// only place comment keys (`c`, `r`, `z`) apply.
    fn code_preview_focused(&self) -> bool {
        self.focus == FocusArea::Main
            && self.right_pane.focused == right_pane::RightPaneFocus::Steps
            && self.right_pane.steps.tabs.selected_index() == 0
            && !self.right_pane.overview_active
    }

    /// Whether the focused code preview is in a mode Esc leaves first
    /// (visual selection, column cursor), ahead of clearing its search.
    pub fn preview_wants_esc(&self) -> bool {
        self.focus == FocusArea::Main && self.right_pane.preview_wants_esc()
    }

    /// Whether keys that act on a comment thread (`r` reply, `E` edit, `d` delete)
    /// reach one: the code preview, or the comment list beside it.
    fn comment_thread_focused(&self) -> bool {
        self.code_preview_focused()
            || (self.focus == FocusArea::Main && self.right_pane.rail_has_focus())
    }

    /// The ordered list of focusable areas in the left pane.
    ///
    /// When the left pane is expanded (Half/Full), only the panes that are
    /// actually rendered are included, so Tab can't move focus to a hidden
    /// pane. The content panel is shown alongside the search bar, while the
    /// context and filters panels are shown alone.
    fn left_pane_focus_cycle(&self) -> Vec<FocusArea> {
        // All left-pane areas, in tab order. Used in regular mode and as the
        // fallback for expanded mode, mirroring LeftPane::render()'s fallback
        // which draws every panel.
        let mut all = vec![
            FocusArea::Search,
            FocusArea::ContextPanel,
            FocusArea::FiltersPanel,
            FocusArea::ContentPanel,
        ];
        // Bookmark creation mode has no Filters panel.
        if self.left_pane.is_creating() {
            all.retain(|area| *area != FocusArea::FiltersPanel);
        }
        match self.left_pane_size {
            LeftPaneSize::Regular => all,
            LeftPaneSize::Half | LeftPaneSize::Full => {
                match self.left_pane.expanded_focus() {
                    // Content panel is rendered together with the search bar.
                    FocusArea::ContentPanel => {
                        vec![FocusArea::Search, FocusArea::ContentPanel]
                    }
                    // Context/Filters panels are rendered alone.
                    FocusArea::ContextPanel => vec![FocusArea::ContextPanel],
                    FocusArea::FiltersPanel => vec![FocusArea::FiltersPanel],
                    _ => all,
                }
            }
        }
    }

    /// The sections of the stacked (portrait) layout in Tab order, top to
    /// bottom: the lists column, then the preview and, unless it's hidden
    /// (a collection overview has no details), the details pane under it.
    fn stacked_focus_cycle(&self) -> Vec<(FocusArea, RightPaneFocus)> {
        let creating = self.left_pane.is_creating();
        let mut cycle: Vec<(FocusArea, RightPaneFocus)> = [
            FocusArea::Search,
            FocusArea::ContextPanel,
            FocusArea::FiltersPanel,
            FocusArea::ContentPanel,
        ]
        .into_iter()
        // Bookmark creation mode has no Filters panel.
        .filter(|area| !(creating && *area == FocusArea::FiltersPanel))
        .map(|area| (area, RightPaneFocus::Steps))
        .collect();
        cycle.push((FocusArea::Main, RightPaneFocus::Steps));
        // Not on a collection overview or in creation mode, which hide it.
        if !self.right_pane.details_hidden() {
            cycle.push((FocusArea::Main, RightPaneFocus::Details));
        }
        cycle
    }

    /// Tab in the stacked layout: move linearly through every section of the
    /// single column, crossing between the lists and the preview, instead of
    /// cycling within the current column. Returns `false` when the last frame
    /// wasn't stacked, leaving Tab to its per-column behaviour.
    fn cycle_stacked_focus(&mut self, forward: bool) -> bool {
        if !self.stacked.get() {
            return false;
        }
        let cycle = self.stacked_focus_cycle();
        let current = cycle.iter().position(|&(area, right)| {
            area == self.focus && (area != FocusArea::Main || right == self.right_pane.focused)
        });
        let len = cycle.len();
        let next = match current {
            Some(i) if forward => (i + 1) % len,
            Some(i) => (i + len - 1) % len,
            None => 0,
        };
        let (area, right) = cycle[next];
        // Walking the column leaves any `+`-expanded section: an expanded
        // panel or details pane hides the others, and Tab must not land on a
        // section that isn't drawn.
        self.left_pane_size = LeftPaneSize::Regular;
        self.left_pane.set_resize_mode(LeftPaneSize::Regular);
        self.details_pane_size = DetailsPaneSize::Regular;
        self.focus = area;
        if area == FocusArea::Main {
            match right {
                RightPaneFocus::Details => self.right_pane.focus_details(),
                _ => self.right_pane.focus_steps(),
            }
        }
        tracing::debug!(target: "codemark::ui", focus = ?self.focus, forward, "stacked focus cycle");
        // Reaching the list re-previews its selection only if the preview is
        // for a different item (say a tag filter, applied while away, moved
        // the selection). Re-previewing the same item would swap an entered
        // collection's steps back to its overview just for walking the column.
        let refresh =
            area == FocusArea::ContentPanel && self.content_selection() != self.previewed_selection;
        self.update_focus_state_with(refresh);
        true
    }

    /// Whether `←`/`→` page the focused right pane's collection steps rather
    /// than switch columns: only while the step pager is drawn, which an
    /// expanded details pane (`+`) hides.
    pub(crate) fn arrows_page_steps(&self) -> bool {
        self.focus == FocusArea::Main
            && self.right_pane.has_step_pager()
            && !self.details_pane_size.is_expanded()
    }

    /// `←`/`→`: move focus to the other column, landing on the panel it last
    /// had focused (the right pane keeps its section; the left column returns
    /// to [`Self::last_left_focus`]). Returns `false` where there's no other
    /// column to move to: the single-column (stacked) layout, or already on
    /// that side.
    pub fn focus_column(&mut self, right: bool) -> bool {
        // Portrait is one column even when a section is fullscreen (which
        // leaves `stacked` unset), so check the layout, not the render mode.
        if self.is_portrait() {
            return false;
        }
        let on_left_list = matches!(
            self.focus,
            FocusArea::ContextPanel | FocusArea::FiltersPanel | FocusArea::ContentPanel
        );
        match (right, self.focus) {
            (true, _) if on_left_list => {
                self.focus = FocusArea::Main;
                // The remembered section may be hidden now (say an overview
                // replaced the steps): fall back to one that's drawn.
                self.right_pane.ensure_visible_focus();
                tracing::debug!(
                    target: "codemark::ui",
                    section = ?self.right_pane.focused,
                    "focus right column"
                );
                self.update_focus_state();
                true
            }
            (false, FocusArea::Main) => {
                // An expanded left pane draws only some panels: fall back to
                // the content list when the remembered one isn't drawn.
                let cycle = self.left_pane_focus_cycle();
                self.focus = if cycle.contains(&self.last_left_focus) {
                    self.last_left_focus
                } else {
                    FocusArea::ContentPanel
                };
                tracing::debug!(target: "codemark::ui", focus = ?self.focus, "focus left column");
                // Back on the list, re-preview only if the selection moved
                // while away (as the stacked Tab walk does), so returning to an
                // entered collection doesn't swap its steps for the overview.
                let refresh = self.focus == FocusArea::ContentPanel
                    && self.content_selection() != self.previewed_selection;
                self.update_focus_state_with(refresh);
                true
            }
            // Already on that side, or in the search bar / filter input.
            _ => false,
        }
    }

    /// Cycle to the next focusable area within the current pane.
    pub fn next_focus(&mut self) {
        if self.cycle_stacked_focus(true) {
            return;
        }
        match self.focus {
            FocusArea::Main => {
                self.right_pane.cycle_internal_focus(true);
            }
            _ => {
                let cycle = self.left_pane_focus_cycle();
                self.focus = match cycle.iter().position(|&f| f == self.focus) {
                    Some(i) => cycle[(i + 1) % cycle.len()],
                    None => cycle[0],
                };
            }
        }
        tracing::debug!(target: "codemark::ui", focus = ?self.focus, "next_focus");
        self.update_focus_state();
    }

    /// Cycle to the previous focusable area within the current pane.
    pub fn previous_focus(&mut self) {
        if self.cycle_stacked_focus(false) {
            return;
        }
        match self.focus {
            FocusArea::Main => {
                self.right_pane.cycle_internal_focus(false);
            }
            _ => {
                let cycle = self.left_pane_focus_cycle();
                self.focus = match cycle.iter().position(|&f| f == self.focus) {
                    Some(i) => cycle[(i + cycle.len() - 1) % cycle.len()],
                    None => cycle[0],
                };
            }
        }
        tracing::debug!(target: "codemark::ui", focus = ?self.focus, "previous_focus");
        self.update_focus_state();
    }

    /// Update focus state based on current focus area.
    fn update_focus_state(&mut self) {
        self.update_focus_state_with(true);
    }

    /// [`update_focus_state`](Self::update_focus_state), optionally without
    /// refreshing the right-pane preview when the content panel gains focus.
    fn update_focus_state_with(&mut self, refresh_preview: bool) {
        // Reset all focus
        self.left_pane.search.set_focus(false);
        self.left_pane.context_panel.set_focus(false);
        self.left_pane.filters_panel.set_focus(false);
        self.left_pane.content_panel.set_focus(false);
        self.left_pane.file_search.set_focus(false);
        self.left_pane.files_panel.set_focus(false);
        self.right_pane.set_focus(false);

        // If in filter mode, don't set visual focus on any panel
        // This keeps panes visually inactive while the user is typing in the filter bar at the bottom
        if self.focus == FocusArea::Filter {
            return;
        }

        if matches!(
            self.focus,
            FocusArea::ContextPanel | FocusArea::FiltersPanel | FocusArea::ContentPanel
        ) {
            self.last_left_focus = self.focus;
        }

        // Moving focus to the preview pane restores the left pane to its
        // default size. Otherwise an expanded left pane (Half/Full from `+`)
        // stays applied behind the preview, leaving the default vertical-split
        // layout unreachable while focus is on Main (preview cycles a separate
        // RightPaneSize state that never touches left_pane_size).
        if self.focus == FocusArea::Main {
            self.left_pane_size = LeftPaneSize::Regular;
        } else {
            // Leaving the preview pane resets its expansion (the `+`/`-`
            // fullscreen state). Otherwise an expanded, full-width preview keeps
            // rendering RenderMode::RightOnly after focus moves to a left panel,
            // hiding the now-focused pane entirely.
            self.right_pane_size = RightPaneSize::Regular;
            self.details_pane_size = DetailsPaneSize::Regular;
        }

        // Sync focused area and resize mode to left pane
        self.left_pane.set_focused_area(self.focus);
        self.left_pane.set_resize_mode(self.left_pane_size);

        // Set focus on current area
        match self.focus {
            FocusArea::Search => {
                self.left_pane.search_bar_mut().set_focus(true);
            }
            FocusArea::ContextPanel => {
                self.left_pane.context_panel.set_focus(true);
            }
            FocusArea::FiltersPanel => {
                self.left_pane.filters_panel.set_focus(true);
            }
            // The Files list previews its own selection (see `file_finder`).
            FocusArea::ContentPanel if self.left_pane.is_creating() => {
                self.left_pane.files_panel.set_focus(true);
            }
            FocusArea::ContentPanel => {
                self.left_pane.content_panel.set_focus(true);
                if refresh_preview {
                    self.update_content_live_preview();
                }
            }
            FocusArea::Main => {
                self.right_pane.set_focus(true);
            }
            FocusArea::Filter => {} // Visual focus is handled by early return above
        }
    }

    /// Copy text to the system clipboard (native, or OSC 52 over SSH).
    pub(crate) fn copy_to_clipboard(
        &mut self,
        text: &str,
    ) -> Result<crate::clipboard::CopyOutcome, String> {
        self.clipboard.copy(text)
    }

    /// Copy `text` and queue a notification: `success_message` when it worked
    /// (`None` uses the generic "Copied N chars"), the error otherwise.
    pub(crate) fn copy_and_notify(&mut self, text: &str, success_message: Option<String>) {
        let notification = match self.copy_to_clipboard(text) {
            Ok(outcome) => HealNotification {
                message: success_message.unwrap_or_else(|| outcome.message()),
                success: true,
            },
            Err(e) => HealNotification { message: format!("Failed to copy: {e}"), success: false },
        };
        self.pending_notification = Some(notification);
    }
}

/// Render mode for the browser layout.
enum RenderMode {
    /// Both left and right panes are visible
    Both,
    /// Only left pane is visible
    LeftOnly,
    /// Only right pane is visible (fullscreen)
    RightOnly,
}

impl BrowserLayout {
    /// Whether the last frame used the single-column (portrait) layout.
    pub fn is_portrait(&self) -> bool {
        self.portrait.get()
    }

    /// Render the browser layout.
    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        // Portrait stacks the lists column above the preview column instead of
        // beside it (lazygit's portrait mode), and squashes every unfocused
        // section to a title bar so each column shows one expanded section.
        let portrait = self.layout_mode.is_portrait(area.width, area.height);
        self.portrait.set(portrait);
        let (left_constraints, render_mode) = if self.right_pane_size.is_fullscreen()
            || self.details_pane_size.is_fullscreen()
        {
            // Right pane (or details) takes full width
            (vec![Constraint::Percentage(100)], RenderMode::RightOnly)
        } else {
            // Use left pane size to determine layout
            let left_percent = self.left_pane_size.left_width_percent();
            if portrait && self.left_pane_size == LeftPaneSize::Regular {
                // Stacked, the lists column is sized to its content: the
                // expanded section gets the standard height whichever of
                // Repos, Tags or Content it is, so the preview below doesn't
                // jump as focus moves; the preview takes the rest.
                (
                    vec![Constraint::Length(self.left_pane.stacked_height()), Constraint::Min(0)],
                    RenderMode::Both,
                )
            } else if let Some(right_percent) = self.left_pane_size.right_width_percent() {
                // Both panes visible
                (
                    vec![
                        Constraint::Percentage(left_percent),
                        Constraint::Percentage(right_percent),
                    ],
                    RenderMode::Both,
                )
            } else {
                // Only left pane visible (right hidden)
                (vec![Constraint::Percentage(100)], RenderMode::LeftOnly)
            }
        };

        let chunks = Layout::default()
            .direction(if portrait { Direction::Vertical } else { Direction::Horizontal })
            .constraints(left_constraints)
            .split(area);

        self.stacked.set(portrait && matches!(render_mode, RenderMode::Both));
        // A modal popup holds focus while it's open, so the panes under it draw
        // released and only the popup wears the focused frame.
        crate::browser::tabs::render_behind_popup(self.has_active_dialog(), || match render_mode {
            RenderMode::Both => {
                self.left_pane.render_with(chunks[0], buf, portrait);
                self.right_pane.render_with(
                    chunks[1],
                    buf,
                    RightPaneSize::Regular,
                    self.details_pane_size,
                    portrait,
                );
            }
            RenderMode::LeftOnly => {
                self.left_pane.render(chunks[0], buf);
                // The right pane isn't drawn; clear its stale hit-test areas so a
                // click or scroll can't reach it based on the previous layout.
                self.right_pane.invalidate_areas();
            }
            RenderMode::RightOnly => {
                self.right_pane.render(
                    chunks[0],
                    buf,
                    self.right_pane_size.effective(portrait),
                    self.details_pane_size,
                );
                // The left pane isn't drawn; clear its children's stale hit-test
                // areas so a click can't focus them based on the previous layout.
                self.left_pane.invalidate_areas();
            }
        });

        // Modal dialogs draw last so they overlay every pane.
        self.render_dialog(area, buf);
        self.render_branch_picker(area, buf);
        self.render_agent_picker(area, buf);
        self.render_collection_picker(area, buf);
        self.render_tag_input(area, buf);
        self.render_comment_draft(area, buf);
    }
}

impl Component for BrowserLayout {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        self.render(area, buf);
    }

    fn handle_event(&mut self, event: &Event) -> bool {
        self.handle_event(event)
    }

    fn focused(&self) -> bool {
        true // Always has some focused component
    }

    fn set_focus(&mut self, _focused: bool) {
        // BrowserLayout always manages its own focus
    }

    fn size_constraints(&self) -> crate::component::SizeConstraints {
        crate::component::SizeConstraints::min(40, 20)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EventHandler, EventHandlerConfig};
    use codemark_core::storage::db::Database;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    fn test_layout() -> BrowserLayout {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::open(&dir.path().join("test.db")).expect("open db");
        let handler = EventHandler::new(EventHandlerConfig::default()).expect("event handler");
        // Keep the tempdir alive for the duration of the test by leaking it;
        // the OS reclaims it when the test process exits.
        std::mem::forget(dir);
        BrowserLayout::new(db, handler)
    }

    /// Create a temp repo directory with an initialized `<root>/.codemark/codemark.db`,
    /// mirroring the on-disk layout `RepoWorkspace` opens against (see
    /// `RepoWorkspace::db_path`). The tempdir is leaked so it outlives the returned
    /// root; the OS reclaims it at process exit.
    fn temp_repo_root() -> std::path::PathBuf {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        Database::create(&root.join(".codemark").join("codemark.db")).expect("init db");
        std::mem::forget(dir);
        root
    }

    /// A layout whose focus db is a real on-disk repo (so `RepoWorkspace::set_scope`
    /// can add sibling repos), plus the repo roots for driving scope changes.
    fn repo_layout() -> (BrowserLayout, std::path::PathBuf) {
        let root = temp_repo_root();
        let db = Database::open(&root.join(".codemark").join("codemark.db")).expect("open db");
        let handler = EventHandler::new(EventHandlerConfig::default()).expect("event handler");
        (BrowserLayout::new(db, handler), root)
    }

    #[test]
    fn extract_remote_tour_id_normalizes_url() {
        let id = "5efea669-1234";
        // Bare path segment.
        assert_eq!(
            BrowserLayout::extract_remote_tour_id(&format!("http://h:8080/tours/{id}")),
            Some(id)
        );
        // Trailing slash, query string, and fragment must not corrupt the id.
        assert_eq!(
            BrowserLayout::extract_remote_tour_id(&format!("http://h/tours/{id}/")),
            Some(id)
        );
        assert_eq!(
            BrowserLayout::extract_remote_tour_id(&format!("http://h/tours/{id}?foo=bar")),
            Some(id)
        );
        assert_eq!(
            BrowserLayout::extract_remote_tour_id(&format!("http://h/tours/{id}#frag")),
            Some(id)
        );
        // No usable segment.
        assert_eq!(BrowserLayout::extract_remote_tour_id("/"), None);
        assert_eq!(BrowserLayout::extract_remote_tour_id(""), None);
    }

    #[test]
    fn collection_health_status_prefers_live_over_persisted() {
        use codemark_core::engine::bookmark::CollectionHealth;
        // A cached live status wins over the persisted snapshot — this is the
        // fix: a collection persisted as Active shows Drifted once its bookmarks
        // are resolved live and found to have drifted.
        assert_eq!(
            collection_health_status(Some(CollectionHealth::Active), Some(HealthStatus::Drifted),),
            HealthStatus::Drifted
        );
        assert_eq!(
            collection_health_status(Some(CollectionHealth::Active), Some(HealthStatus::Broken)),
            HealthStatus::Broken
        );
        // No live value yet → fall back to the persisted mapping.
        assert_eq!(
            collection_health_status(Some(CollectionHealth::Active), None),
            HealthStatus::Healthy
        );
        assert_eq!(
            collection_health_status(Some(CollectionHealth::Stale), None),
            HealthStatus::Broken
        );
        assert_eq!(collection_health_status(None, None), HealthStatus::Unknown);
    }

    #[test]
    fn health_key_isolates_same_id_across_repos() {
        // Two checked repos hold an item with the SAME id (e.g. a published tour
        // imported into both). Keying the live-health cache by (repo_root, id)
        // must give them distinct buckets so one repo's dot can't overwrite the
        // other's.
        let mut map: HashMap<String, HealthStatus> = HashMap::new();
        let id = "01J000000000000000000SHARED";
        let root_a = "/home/u/repo-a";
        let root_b = "/home/u/repo-b";

        let key_a = health_key(Some(root_a), id);
        let key_b = health_key(Some(root_b), id);
        assert_ne!(key_a, key_b, "same id in different repos must produce different keys");

        // Apply each repo's own live status; they must not collide.
        map.insert(key_a.clone(), HealthStatus::Healthy);
        map.insert(key_b.clone(), HealthStatus::Broken);
        assert_eq!(map.get(&key_a).copied(), Some(HealthStatus::Healthy));
        assert_eq!(map.get(&key_b).copied(), Some(HealthStatus::Broken));

        // A bare-id lookup (the old, buggy behavior) misses entirely, proving the
        // buckets are namespaced by repo.
        assert_eq!(map.get(id), None);

        // The unit-separator makes the composite key unambiguous, and a missing
        // repo_root folds to the empty prefix (its own bucket).
        assert_eq!(health_key(Some(root_a), id), format!("{root_a}\u{1f}{id}"));
        assert_ne!(health_key(None, id), health_key(Some(root_a), id));
    }

    #[test]
    fn focusing_preview_restores_default_left_pane_size() {
        let mut layout = test_layout();

        // Simulate the user expanding the left pane while a left panel is focused.
        layout.set_focus(FocusArea::ContentPanel);
        layout.set_left_pane_size(LeftPaneSize::Half);
        assert_eq!(layout.left_pane_size(), LeftPaneSize::Half);

        // Pressing Enter on a bookmark/collection moves focus to the preview pane.
        // The default vertical-split layout must be reachable again, so the left
        // pane size resets to Regular instead of staying expanded behind the preview.
        layout.set_focus(FocusArea::Main);
        assert_eq!(layout.left_pane_size(), LeftPaneSize::Regular);
    }

    #[test]
    fn leaving_preview_resets_fullscreen_expansion() {
        let mut layout = test_layout();

        // Enter the preview pane and expand it to full width via `+`.
        layout.set_focus(FocusArea::Main);
        layout.right_pane_size = RightPaneSize::Full;
        layout.details_pane_size = DetailsPaneSize::Full;

        // Pressing Esc moves focus back to the bookmarks panel. The fullscreen
        // expansion must reset so the now-focused panel is actually visible
        // instead of staying hidden behind a full-width preview.
        layout.set_focus(FocusArea::ContentPanel);
        assert_eq!(layout.right_pane_size, RightPaneSize::Regular);
        assert_eq!(layout.details_pane_size, DetailsPaneSize::Regular);
    }

    /// Render `layout` into a fresh `width` x `height` buffer.
    fn render_at(layout: &BrowserLayout, width: u16, height: u16) {
        let area = Rect::new(0, 0, width, height);
        layout.render(area, &mut Buffer::empty(area));
    }

    #[test]
    fn portrait_stacks_lists_above_preview_and_squashes_sections_but_not_search() {
        let mut layout = test_layout();
        layout.layout_mode = LayoutMode::Portrait;
        layout.set_focus(FocusArea::ContentPanel);
        render_at(&layout, 80, 30);

        let content = layout.left_pane.content_panel.last_area();
        let right = layout.right_pane.last_area();
        assert_eq!(right.width, 80, "the preview column takes the full width");
        assert!(content.bottom() <= right.y, "lists sit above the preview: {content:?} {right:?}");
        assert_eq!(layout.left_pane.search.last_area().height, 3, "search stays framed unfocused");
        assert_eq!(layout.left_pane.context_panel.last_area().height, 1);
        assert_eq!(layout.left_pane.filters_panel.last_area().height, 1);
        assert!(content.height >= 3, "the active Content list stays expanded");
    }

    #[test]
    fn portrait_expands_the_focused_left_section_only() {
        let mut layout = test_layout();
        layout.layout_mode = LayoutMode::Portrait;
        layout.set_focus(FocusArea::ContextPanel);
        render_at(&layout, 80, 30);

        assert!(layout.left_pane.context_panel.last_area().height >= 3);
        assert_eq!(layout.left_pane.filters_panel.last_area().height, 1);
        assert_eq!(layout.left_pane.content_panel.last_area().height, 1);
        assert!(layout.left_pane.content_panel.is_collapsed());
    }

    #[test]
    fn stacked_sections_share_the_standard_height() {
        let mut layout = test_layout();
        layout.layout_mode = LayoutMode::Portrait;
        for focus in [FocusArea::ContextPanel, FocusArea::FiltersPanel, FocusArea::ContentPanel] {
            layout.set_focus(focus);
            render_at(&layout, 80, 40);
            let expanded = [
                layout.left_pane.context_panel.last_area(),
                layout.left_pane.filters_panel.last_area(),
                layout.left_pane.content_panel.last_area(),
            ]
            .into_iter()
            .map(|area| area.height)
            .max();
            assert_eq!(expanded, Some(left_pane::STACKED_SECTION_ROWS), "{focus:?} expanded");
            assert_eq!(
                layout.right_pane.last_area().y,
                3 + left_pane::STACKED_SECTION_ROWS + 2,
                "{focus:?}: the preview starts at the same row",
            );
        }
    }

    #[test]
    fn tab_walks_the_stacked_column_top_to_bottom() {
        let mut layout = test_layout();
        layout.layout_mode = LayoutMode::Portrait;
        layout.set_focus(FocusArea::ContentPanel);
        render_at(&layout, 80, 30);

        layout.next_focus();
        assert_eq!(layout.focus, FocusArea::Main);
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps);
        layout.next_focus();
        assert_eq!(layout.focus, FocusArea::Main);
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Details);
        layout.next_focus();
        assert_eq!(layout.focus, FocusArea::Search, "wraps to the top of the column");

        layout.previous_focus();
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Details);
        layout.previous_focus();
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps);
        layout.previous_focus();
        assert_eq!(layout.focus, FocusArea::ContentPanel, "Shift+Tab climbs back up");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stacked_tab_back_to_the_list_keeps_the_entered_collection() {
        use crate::event::Event;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let root = seeded_repo(
            "bm-stack",
            "fn stack",
            "src/s.rs",
            "fn stack() -> u8 { 1 }\n",
            "col-stack",
            "StackTour",
        );
        let db = Database::open(&root.join(".codemark").join("codemark.db")).expect("open db");
        let handler = EventHandler::new(EventHandlerConfig::default()).expect("event handler");
        let mut layout = BrowserLayout::new(db, handler);
        layout.layout_mode = LayoutMode::Portrait;
        let collections_pos = layout.tab_position(ContentTab::Collections);
        layout.left_pane.content_panel.tabs.set_selected(collections_pos);
        layout.set_focus(FocusArea::ContentPanel);
        render_at(&layout, 80, 30);
        assert!(layout.right_pane.overview_active, "the list shows the collection overview");

        layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(!layout.right_pane.overview_active, "Enter shows the collection's steps");
        let steps = layout.right_pane.steps_data.len();
        assert!(steps > 0, "the entered collection has steps");

        // Walk the whole column back round to the list without moving the selection.
        render_at(&layout, 80, 30);
        layout.set_focus(FocusArea::Main);
        // Preview -> details -> search -> Repos -> Tags -> list.
        for _ in 0..5 {
            layout.next_focus();
            render_at(&layout, 80, 30);
        }
        assert_eq!(layout.focus, FocusArea::ContentPanel);
        assert!(!layout.right_pane.overview_active, "returning to the list keeps the steps");
        assert_eq!(layout.right_pane.steps_data.len(), steps);
        assert_eq!(layout.right_pane.details.last_area().height, 1, "details bar still shown");
    }

    /// A single-repo layout seeded with one collection (one step), its
    /// Collections tab selected and the Content panel focused.
    fn collection_layout(mode: LayoutMode) -> BrowserLayout {
        content_layout(mode, ContentTab::Collections)
    }

    /// [`collection_layout`] with the `tab` Content tab selected instead.
    fn content_layout(mode: LayoutMode, tab: ContentTab) -> BrowserLayout {
        let root = seeded_repo(
            "bm-enter",
            "fn enter",
            "src/e.rs",
            "fn enter() -> u8 { 1 }\n",
            "col-enter",
            "EnterTour",
        );
        let db = Database::open(&root.join(".codemark").join("codemark.db")).expect("open db");
        let handler = EventHandler::new(EventHandlerConfig::default()).expect("event handler");
        let mut layout = BrowserLayout::new(db, handler);
        layout.layout_mode = mode;
        let tab_pos = layout.tab_position(tab);
        layout.left_pane.content_panel.tabs.set_selected(tab_pos);
        layout.set_focus(FocusArea::ContentPanel);
        layout
    }

    fn press(layout: &mut BrowserLayout, code: ratatui::crossterm::event::KeyCode) {
        use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
        layout.handle_event(&crate::event::Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrows_move_between_columns_and_each_recalls_its_panel() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = content_layout(LayoutMode::Landscape, ContentTab::Bookmarks);
        render_at(&layout, 140, 40);

        // The left column remembers its last list (Tags here)...
        layout.set_focus(FocusArea::FiltersPanel);
        // ...and the right column its section (the details).
        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::Main);
        layout.right_pane.focus_details();
        render_at(&layout, 140, 40);

        press(&mut layout, KeyCode::Left);
        assert_eq!(layout.focus, FocusArea::FiltersPanel, "back to the left column's panel");
        press(&mut layout, KeyCode::Left);
        assert_eq!(layout.focus, FocusArea::FiltersPanel, "no column further left");

        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::Main);
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Details, "back to the details");
        assert!(layout.right_pane.details.focused, "and it holds focus");
        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::Main, "no column further right");
        let switch = |layout: &BrowserLayout| {
            layout.get_help_bindings().iter().any(|&(key, _)| key == "←/→")
        };
        assert!(switch(&layout), "the help lists column switching");
        layout.set_focus(FocusArea::Search);
        assert!(!switch(&layout), "not while the arrows edit the query");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrows_leave_the_search_bar_and_the_stacked_column_alone() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = content_layout(LayoutMode::Landscape, ContentTab::Bookmarks);
        render_at(&layout, 140, 40);
        layout.set_focus(FocusArea::Search);
        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::Search, "the arrows move the text cursor");

        let mut layout = content_layout(LayoutMode::Portrait, ContentTab::Bookmarks);
        render_at(&layout, 80, 30);
        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::ContentPanel, "one column: nowhere to go");

        // Still one column with the list fullscreen (no longer "stacked").
        layout.set_left_pane_size(LeftPaneSize::Full);
        render_at(&layout, 80, 30);
        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::ContentPanel, "fullscreen portrait: still none");
        assert_eq!(layout.left_pane_size, LeftPaneSize::Full, "and the list stays fullscreen");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrow_back_after_moving_to_another_collection_focuses_its_overview() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = collection_layout(LayoutMode::Landscape);
        let db = layout.workspace.focus_db();
        db.insert_collection(&e2e_collection("col-other", "OtherTour")).expect("seed collection");
        db.add_to_collection("col-other", &["bm-enter".to_string()]).expect("populate");
        layout.update_tours_collections();
        layout.set_focus(FocusArea::ContentPanel);
        render_at(&layout, 140, 40);

        // Enter a collection and focus its details.
        press(&mut layout, KeyCode::Enter);
        assert!(!layout.right_pane.overview_active, "entered: steps and details");
        press(&mut layout, KeyCode::Right);
        layout.right_pane.focus_details();
        layout.update_focus_state();
        render_at(&layout, 140, 40);

        // Back to the list, onto another collection: its overview hides the details.
        press(&mut layout, KeyCode::Left);
        assert_eq!(layout.focus, FocusArea::ContentPanel);
        press(&mut layout, KeyCode::Char('j'));
        render_at(&layout, 140, 40);
        assert!(layout.right_pane.overview_active, "the other collection's overview");

        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::Main);
        assert!(layout.right_pane.overview.focused(), "lands on the visible overview");
        assert!(!layout.right_pane.details.focused, "not the hidden details");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn help_describes_enter_by_the_code_previews_cursor_mode() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = collection_layout(LayoutMode::Landscape);
        layout.set_focus(FocusArea::ContentPanel);
        render_at(&layout, 140, 40);
        let enter = |layout: &BrowserLayout| {
            layout.get_help_bindings().into_iter().find(|&(key, _)| key == "Enter").map(|b| b.1)
        };

        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::Main);
        assert_eq!(enter(&layout), Some("Open collection / Open link"), "on the overview");

        press(&mut layout, KeyCode::Enter);
        render_at(&layout, 140, 40);
        assert!(layout.code_preview_focused(), "entered: the code preview has focus");
        assert_eq!(enter(&layout), Some("Column cursor (finer selection)"));

        press(&mut layout, KeyCode::Enter);
        assert_eq!(enter(&layout), Some("Back to line selection"), "in the column cursor");

        press(&mut layout, KeyCode::Enter);
        assert_eq!(enter(&layout), Some("Column cursor (finer selection)"), "toggled back");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrows_page_an_entered_collections_steps() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = collection_layout(LayoutMode::Landscape);
        let db = layout.workspace.focus_db();
        db.insert_bookmark(&e2e_bookmark("bm-second", "fn second", "src/e.rs"))
            .expect("seed bookmark");
        db.add_to_collection("col-enter", &["bm-second".to_string()]).expect("populate");
        layout.update_tours_collections();
        layout.set_focus(FocusArea::ContentPanel);
        render_at(&layout, 140, 40);

        // On the overview there's no pager: → switches columns.
        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::Main);
        press(&mut layout, KeyCode::Enter);
        assert!(!layout.right_pane.overview_active, "entered: steps and details");
        assert_eq!(layout.right_pane.pager_total, 2);
        let pages = |layout: &BrowserLayout| {
            layout.get_help_bindings().iter().any(|&(key, _)| key == "→/l")
        };
        assert!(pages(&layout), "the help lists arrow paging");

        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.right_pane.pager_current, 1, "→ pages to the next step");
        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.right_pane.pager_current, 1, "no step past the last");
        press(&mut layout, KeyCode::Left);
        assert_eq!(layout.right_pane.pager_current, 0, "← pages back");
        press(&mut layout, KeyCode::Left);
        assert_eq!(layout.focus, FocusArea::Main, "← on the first step stays in the steps");

        // An expanded details pane hides the pager: the arrows switch columns.
        layout.right_pane.focus_details();
        layout.details_pane_size = DetailsPaneSize::Half;
        assert!(!pages(&layout), "no arrow paging without a pager");
        press(&mut layout, KeyCode::Left);
        assert_eq!(layout.focus, FocusArea::ContentPanel, "← returns to the list");
        assert_eq!(layout.right_pane.pager_current, 0, "and leaves the step alone");
        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::Main);

        // Esc still leaves the steps for the list.
        layout.details_pane_size = DetailsPaneSize::Regular;
        press(&mut layout, KeyCode::Esc);
        assert_eq!(layout.focus, FocusArea::ContentPanel);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrow_into_an_overview_lands_on_it_not_the_hidden_details() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = collection_layout(LayoutMode::Landscape);
        render_at(&layout, 140, 40);
        assert!(layout.right_pane.overview_active, "the collection list previews its overview");

        // Details remembered from an earlier visit, now hidden by the overview.
        layout.right_pane.focus_details();
        layout.set_focus(FocusArea::ContentPanel);
        press(&mut layout, KeyCode::Right);
        assert_eq!(layout.focus, FocusArea::Main);
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps);
        assert!(layout.right_pane.overview.focused(), "the visible overview holds focus");
        assert!(!layout.right_pane.details.focused);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stacked_tab_round_the_column_keeps_a_navigated_to_collection_entered() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = collection_layout(LayoutMode::Portrait);
        let db = layout.workspace.focus_db();
        db.insert_collection(&e2e_collection("col-other", "OtherTour")).expect("seed collection");
        db.add_to_collection("col-other", &["bm-enter".to_string()]).expect("populate");
        layout.update_tours_collections();
        layout.set_focus(FocusArea::ContentPanel);
        render_at(&layout, 80, 30);

        // Navigate to a collection with the keyboard, then enter it.
        press(&mut layout, KeyCode::Char('j'));
        render_at(&layout, 80, 30);
        press(&mut layout, KeyCode::Enter);
        assert!(!layout.right_pane.overview_active, "Enter shows the collection's steps");

        // Walk the whole column twice, rendering every frame as the app does.
        for _ in 0..12 {
            press(&mut layout, KeyCode::Tab);
            render_at(&layout, 80, 30);
            assert!(!layout.right_pane.overview_active, "steps stay at {:?}", layout.focus);
            assert!(!layout.right_pane.details.last_area().is_empty(), "details stay shown");
        }
        for _ in 0..3 {
            press(&mut layout, KeyCode::BackTab);
            render_at(&layout, 80, 30);
            assert!(!layout.right_pane.overview_active, "steps stay at {:?}", layout.focus);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stacked_tab_back_to_the_list_re_previews_a_changed_selection() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = collection_layout(LayoutMode::Portrait);
        // A second collection, so the selection can move while focus is away.
        let db = layout.workspace.focus_db();
        db.insert_collection(&e2e_collection("col-other", "OtherTour")).expect("seed collection");
        db.add_to_collection("col-other", &["bm-enter".to_string()]).expect("populate");
        layout.update_tours_collections();
        layout.set_focus(FocusArea::ContentPanel);
        render_at(&layout, 80, 30);

        press(&mut layout, KeyCode::Enter);
        assert!(!layout.right_pane.overview_active, "entered the first collection");
        render_at(&layout, 80, 30);
        layout.next_focus(); // preview -> details
        layout.next_focus(); // -> search

        // Something (e.g. a tag filter) moves the list selection meanwhile.
        let panel = layout.left_pane.content_panel.active_panel_mut().expect("collections");
        let current = panel.selected_index().expect("a selection");
        panel.set_selected(if current == 0 { 1 } else { 0 });
        let moved_to = layout.content_selection();

        for _ in 0..3 {
            layout.next_focus(); // Repos, Tags, list
            render_at(&layout, 80, 30);
        }
        assert_eq!(layout.focus, FocusArea::ContentPanel);
        assert!(layout.right_pane.overview_active, "the preview follows the new selection");
        assert_eq!(layout.previewed_selection, moved_to);
    }

    #[test]
    fn stacked_tab_leaves_expanded_sections() {
        let mut layout = test_layout();
        layout.layout_mode = LayoutMode::Portrait;
        layout.set_focus(FocusArea::ContextPanel);
        layout.left_pane_size = LeftPaneSize::Half;
        layout.left_pane.set_resize_mode(LeftPaneSize::Half);
        render_at(&layout, 80, 30);

        layout.previous_focus();
        assert_eq!(layout.focus, FocusArea::Search);
        assert_eq!(layout.left_pane_size, LeftPaneSize::Regular, "search is drawn again");
        render_at(&layout, 80, 30);
        assert!(!layout.left_pane.search.last_area().is_empty(), "focus lands on a drawn bar");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enter_on_a_collection_focuses_the_preview() {
        use ratatui::crossterm::event::KeyCode;
        for mode in [LayoutMode::Landscape, LayoutMode::Portrait] {
            let mut layout = collection_layout(mode);
            render_at(&layout, 120, 40);
            press(&mut layout, KeyCode::Enter);
            assert_eq!(layout.focus, FocusArea::Main, "{mode:?}");
            assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps, "{mode:?}: the preview");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enter_on_a_collection_focuses_the_preview_after_reading_details() {
        use ratatui::crossterm::event::KeyCode;
        for mode in [LayoutMode::Landscape, LayoutMode::Portrait] {
            let mut layout = collection_layout(mode);
            render_at(&layout, 120, 40);
            // Enter a collection, read its details, then go back to the list.
            press(&mut layout, KeyCode::Enter);
            render_at(&layout, 120, 40);
            press(&mut layout, KeyCode::Char('5'));
            assert_eq!(layout.right_pane.focused, RightPaneFocus::Details, "{mode:?}");
            press(&mut layout, KeyCode::Char('3'));
            render_at(&layout, 120, 40);

            press(&mut layout, KeyCode::Enter);
            assert_eq!(layout.focus, FocusArea::Main, "{mode:?}");
            assert_eq!(
                layout.right_pane.focused,
                RightPaneFocus::Steps,
                "{mode:?}: Enter lands on the preview, not the details read last",
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enter_on_a_bookmark_focuses_the_preview_after_reading_details() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = content_layout(LayoutMode::Landscape, ContentTab::Bookmarks);
        render_at(&layout, 120, 40);
        press(&mut layout, KeyCode::Char('5'));
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Details);
        press(&mut layout, KeyCode::Char('3'));

        press(&mut layout, KeyCode::Enter);
        assert_eq!(layout.focus, FocusArea::Main);
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps);
    }

    #[test]
    fn stacked_details_expand_below_a_visible_preview() {
        use crate::event::Event;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut layout = test_layout();
        layout.layout_mode = LayoutMode::Portrait;
        layout.set_focus(FocusArea::ContentPanel);
        render_at(&layout, 80, 40);
        assert_eq!(layout.right_pane.details.last_area().height, 1, "a bar until focused");

        layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE)));
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Details, "5 reaches the details");
        render_at(&layout, 80, 40);
        assert_eq!(
            layout.right_pane.details.last_area().height,
            left_pane::STACKED_SECTION_ROWS,
            "focused details take the standard height",
        );
        assert!(!layout.right_pane.steps.is_collapsed(), "the preview stays expanded");

        // Too short for both: the preview keeps a line of code, details give way.
        render_at(&layout, 80, 24);
        assert!(layout.right_pane.steps.last_area().height >= 3);
        assert!(layout.right_pane.details.last_area().height >= 3);
    }

    #[test]
    fn short_landscape_focused_details_collapse_the_preview() {
        let mut layout = test_layout();
        layout.layout_mode = LayoutMode::Landscape;
        layout.set_focus(FocusArea::Main);
        render_at(&layout, 120, 24);
        layout.right_pane.focus_details();
        render_at(&layout, 120, 24);

        assert_eq!(layout.right_pane.focused, RightPaneFocus::Details);
        assert!(layout.right_pane.steps.is_collapsed());
        assert!(layout.right_pane.details.last_area().height >= 3);
    }

    #[test]
    fn tab_stays_within_the_column_in_landscape() {
        let mut layout = test_layout();
        layout.layout_mode = LayoutMode::Landscape;
        layout.set_focus(FocusArea::ContentPanel);
        render_at(&layout, 120, 40);

        layout.next_focus();
        assert_eq!(layout.focus, FocusArea::Search, "wraps within the lists column");
    }

    #[test]
    fn short_landscape_squashes_unfocused_sections() {
        let mut layout = test_layout();
        layout.layout_mode = LayoutMode::Landscape;
        layout.set_focus(FocusArea::ContentPanel);

        render_at(&layout, 120, 40);
        assert_eq!(layout.left_pane.context_panel.last_area().height, 7, "tall: regular heights");

        render_at(&layout, 120, 20);
        assert_eq!(layout.left_pane.context_panel.last_area().height, 1, "short: squashed");
        assert_eq!(layout.left_pane.filters_panel.last_area().height, 1);
        assert!(layout.left_pane.content_panel.last_area().height > 10);
    }

    #[test]
    fn fullscreen_right_pane_invalidates_left_hit_test_areas() {
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::layout::Rect;

        let mut layout = test_layout();
        let area = Rect::new(0, 0, 120, 40);

        // First render in the normal two-pane layout so the left panels record
        // their hit-test areas across the left half of the screen.
        layout.set_focus(FocusArea::ContentPanel);
        let mut buf = Buffer::empty(area);
        layout.render(area, &mut buf);
        assert!(
            !layout.left_pane.content_panel.last_area().is_empty(),
            "content panel should have a recorded area after a normal render",
        );

        // Now the preview pane goes fullscreen: only the right pane is drawn, so
        // the left panels' recorded areas from the previous layout are stale.
        layout.right_pane_size = RightPaneSize::Full;
        let mut buf = Buffer::empty(area);
        layout.render(area, &mut buf);
        assert!(
            layout.left_pane.content_panel.last_area().is_empty(),
            "hidden left panels must clear their hit-test areas when not rendered",
        );

        // A click anywhere (here the left edge, where the content panel used to
        // live) must focus the fullscreen preview pane, not the stale panel.
        // Assign focus directly rather than via `set_focus`, which would reset
        // `right_pane_size` back to Regular and take us out of fullscreen.
        layout.focus = FocusArea::ContentPanel;
        layout.handle_event(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 10,
            modifiers: ratatui::crossterm::event::KeyModifiers::empty(),
        }));
        assert_eq!(
            layout.focus,
            FocusArea::Main,
            "click on a fullscreen preview must focus Main, not a hidden left panel",
        );
    }

    #[test]
    fn clicking_a_bubble_on_another_node_keeps_it_selected() {
        use crate::component::{InlineComment, InlineThread};
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::layout::Rect;

        let mut layout = test_layout();
        let area = Rect::new(0, 0, 120, 40);
        let thread = |id: &str, line: usize, body: &str| InlineThread {
            root_id: id.into(),
            anchor_start: line,
            anchor_end: line,
            start_col: 0,
            end_col: 4,
            entries: vec![InlineComment {
                id: String::new(),
                author: "a".into(),
                when: "today".into(),
                body: body.into(),
            }],
            agent: None,
        };
        let code: String = (0..12).map(|i| format!("line{i}\n")).collect();
        let preview = layout.right_pane.steps.get_step_preview_mut().unwrap();
        preview.set_code(code);
        preview
            .set_threads(vec![thread("first", 1, "first body"), thread("other", 6, "other body")]);
        layout.set_focus(FocusArea::Main);
        let render = |layout: &BrowserLayout| {
            let mut buf = Buffer::empty(area);
            layout.render(area, &mut buf);
            buf
        };
        let buf = render(&layout);

        // Keyboard: cursor on line 1 focuses the first thread.
        layout.right_pane.steps.get_step_preview_mut().unwrap().jump_to_line(1);
        render(&layout);
        let preview = layout.right_pane.steps.get_step_preview_mut().unwrap();
        assert_eq!(preview.focused_thread_id(), Some("first"));

        // Click the other thread's bubble: press, release, then a few frames.
        let (x, y) = (0..area.height)
            .find_map(|y| {
                let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                row.find("other body").map(|b| (row[..b].chars().count() as u16, y))
            })
            .expect("other bubble on screen");
        for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)]
        {
            layout.handle_event(&Event::Mouse(MouseEvent {
                kind,
                column: x,
                row: y,
                modifiers: KeyModifiers::empty(),
            }));
            render(&layout);
        }
        for _ in 0..5 {
            layout.handle_event(&Event::Tick);
            render(&layout);
        }
        let preview = layout.right_pane.steps.get_step_preview_mut().unwrap();
        assert_eq!(preview.focused_thread_id(), Some("other"), "the clicked bubble stays selected");
    }

    #[test]
    fn plus_reaches_a_layout_with_comments_beside_the_code() {
        use crate::component::{InlineComment, InlineThread};
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::layout::Rect;

        let mut layout = test_layout();
        let area = Rect::new(0, 0, 120, 30);
        let thread = |id: &str, line: usize, body: &str| InlineThread {
            root_id: id.into(),
            anchor_start: line,
            anchor_end: line,
            start_col: 0,
            end_col: 4,
            entries: vec![InlineComment {
                id: format!("{id}-root"),
                author: "a".into(),
                when: "today".into(),
                body: body.into(),
            }],
            agent: None,
        };
        let code: String = (0..20).map(|i| format!("line{i}\n")).collect();
        let preview = layout.right_pane.steps.get_step_preview_mut().unwrap();
        preview.set_code(code);
        preview
            .set_threads(vec![thread("first", 2, "first body"), thread("other", 9, "other body")]);
        layout.set_focus(FocusArea::Main);
        layout.right_pane.focus_steps();
        let render = |layout: &BrowserLayout| {
            let mut buf = Buffer::empty(area);
            layout.render(area, &mut buf);
            buf
        };
        let find = |buf: &Buffer, needle: &str| {
            (0..area.height).find_map(|y| {
                let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                row.find(needle).map(|b| (row[..b].chars().count() as u16, y))
            })
        };
        let press = |layout: &mut BrowserLayout, c: char| {
            layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
        };
        render(&layout);
        for _ in 0..2 {
            assert!(press(&mut layout, '+'));
            render(&layout);
        }
        assert_eq!(layout.pane_sizes().1, RightPaneSize::SideComments);

        // The comment list beside the code is its own focus; the details
        // pane below keeps only its Details tab.
        assert_eq!(layout.right_pane.details.tabs.selected_index(), 0, "Details below");
        layout.right_pane.focus_comments();
        let buf = render(&layout);
        let (_, code_y) = find(&buf, "line2").expect("code on screen");
        let (x, y) = find(&buf, "first body").expect("bubble in the side panel");
        assert!(x > area.width / 2, "the bubble is on the right, at column {x}");
        assert_eq!(y, code_y + 1, "the bubble's header is level with line2");
        assert!(layout.right_pane.rail_has_focus());
        // The list ignores Enter, so the help doesn't advertise it there.
        assert!(
            !layout.get_help_bindings().iter().any(|&(key, _)| key == "Enter"),
            "no Enter entry while the comment list has focus"
        );

        let row = |buf: &Buffer, y: u16| -> String {
            (0..area.width).map(|x| buf[(x, y)].symbol()).collect()
        };
        // The frame's bottom border is the first row closing it.
        let frame_bottom = |buf: &Buffer| -> u16 {
            // Heavy while focused, rounded otherwise.
            (1..area.height).find(|&y| row(buf, y).contains(['╯', '┛'])).expect("frame closes")
        };

        // j / k pick threads from the side panel.
        assert!(press(&mut layout, 'j'));
        render(&layout);
        let buf = render(&layout);
        let preview = layout.right_pane.steps.get_step_preview().unwrap();
        assert_eq!(preview.focused_thread_id(), Some("first"));
        // Its keys are on the frame's bottom border and in the key bar, not
        // on the bubble.
        let bottom = frame_bottom(&buf);
        let (hint_x, hint_y) = find(&buf, "r reply").expect("hint on screen");
        assert_eq!(hint_y, bottom, "on the frame's bottom border");
        assert!(hint_x > area.width / 2, "under the side panel");
        assert!(layout.get_status_bindings().iter().any(|b| b.key == "r"), "r in the key bar");

        // One frame holds code and comments: no border between them, no
        // title over the list, the scrollbar at its far right. Below it the
        // details pane shows its Details tab.
        let top = row(&buf, 0);
        assert!(top.contains("Steps"), "{top}");
        assert!(!top.contains("Comments") && !top.contains("Details"), "{top}");
        assert_eq!(top.matches('┓').count(), 1, "one (focused) frame: {top}");
        let plain = row(&buf, 1);
        assert_eq!(plain.matches('┃').count(), 2, "only the frame's sides: {plain}");
        let details_top = row(&buf, bottom + 1);
        assert!(details_top.contains("Details"), "{details_top}");
        assert!(!details_top.contains("Comments"), "no Comments tab: {details_top}");

        // Clicking the border over the list, or under it, focuses the list.
        let click = |layout: &mut BrowserLayout, column: u16, row: u16| {
            layout.handle_event(&Event::Mouse(ratatui::crossterm::event::MouseEvent {
                kind: ratatui::crossterm::event::MouseEventKind::Down(
                    ratatui::crossterm::event::MouseButton::Left,
                ),
                column,
                row,
                modifiers: KeyModifiers::empty(),
            }));
        };
        let x = area.width - 12;
        for y in [0, bottom] {
            layout.right_pane.focus_steps();
            click(&mut layout, x, y);
            assert_eq!(layout.right_pane.focused, RightPaneFocus::Comments, "row {y}");
        }
        // Clicking the details pane focuses it.
        click(&mut layout, x, bottom + 2);
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Details);

        // Tab cycles code → comments → details, and back.
        layout.right_pane.focus_steps();
        layout.set_focus(FocusArea::Main);
        for expected in [RightPaneFocus::Comments, RightPaneFocus::Details, RightPaneFocus::Steps] {
            layout.next_focus();
            assert_eq!(layout.right_pane.focused, expected);
        }
        layout.previous_focus();
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Details);

        // `]` from the list switches the frame's tabs; Info hides the list,
        // which takes focus off it.
        layout.right_pane.focus_comments();
        assert!(press(&mut layout, ']'));
        assert_eq!(layout.right_pane.steps.tabs.selected_index(), right_pane::INFO_TAB_INDEX);
        assert_eq!(layout.right_pane.details.tabs.selected_index(), 0, "details tab untouched");
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps, "focus follows the list");
        let buf = render(&layout);
        assert!(find(&buf, "first body").is_none(), "no list beside Info");
        layout.right_pane.focus_comments();
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps, "no list to focus");

        // `]` in the details pane has no other tab to switch to.
        layout.right_pane.focus_details();
        assert!(press(&mut layout, ']'));
        assert_eq!(layout.right_pane.details.tabs.selected_index(), 0);
        layout.right_pane.steps.tabs.set_selected(0);
        render(&layout);

        // With a pager under it, the frame ends above the pager.
        layout.right_pane.pager_total = 3;
        let buf = render(&layout);
        let bottom = frame_bottom(&buf);
        assert!(!row(&buf, bottom + 1).contains('─'), "pager row: {}", row(&buf, bottom + 1));
        layout.right_pane.pager_total = 0;
        layout.right_pane.focus_comments();
        render(&layout);
        assert!(press(&mut layout, 'j'));
        render(&layout);
        let preview = layout.right_pane.steps.get_step_preview().unwrap();
        assert_eq!(preview.focused_thread_id(), Some("other"));

        // `+` keeps cycling the layout from the side panel: the details pane
        // hides, the preview takes focus, and bubbles are inline again.
        assert!(press(&mut layout, '+'));
        assert_eq!(layout.pane_sizes().1, RightPaneSize::PreviewOnly);
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps);
        render(&layout);
        assert!(!layout.right_pane.steps.get_step_preview().unwrap().is_beside());
    }

    #[test]
    fn portrait_skips_and_hides_the_comments_beside_the_code() {
        use crate::component::{InlineComment, InlineThread};
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::layout::Rect;

        let mut layout = test_layout();
        let area = Rect::new(0, 0, 120, 30);
        let preview = layout.right_pane.steps.get_step_preview_mut().unwrap();
        preview.set_code((0..20).map(|i| format!("line{i}\n")).collect());
        preview.set_threads(vec![InlineThread {
            agent: None,
            root_id: "first".into(),
            anchor_start: 2,
            anchor_end: 2,
            start_col: 0,
            end_col: 4,
            entries: vec![InlineComment {
                id: "first-root".into(),
                author: "a".into(),
                when: "today".into(),
                body: "first body".into(),
            }],
        }]);
        layout.set_focus(FocusArea::Main);
        layout.right_pane.focus_steps();
        let render = |layout: &BrowserLayout| layout.render(area, &mut Buffer::empty(area));
        let press = |layout: &mut BrowserLayout, c: char| {
            layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
        };

        // Wide, `+` reaches the comments beside the code; focus their list.
        layout.layout_mode = LayoutMode::Landscape;
        render(&layout);
        for _ in 0..2 {
            assert!(press(&mut layout, '+'));
            render(&layout);
        }
        assert_eq!(layout.pane_sizes().1, RightPaneSize::SideComments);
        layout.right_pane.focus_comments();
        render(&layout);
        assert!(layout.right_pane.rail_has_focus());

        // Narrowed into a single column, the layout draws as Full: the list
        // is hidden, and the next key reaches the preview instead of the list.
        layout.layout_mode = LayoutMode::Portrait;
        render(&layout);
        assert!(!layout.right_pane.steps.get_step_preview().unwrap().is_beside());
        assert!(press(&mut layout, 'j'), "the key isn't lost on the hidden list");
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps);

        // In portrait `+` / `-` cycle past the side-comments layout.
        layout.right_pane_size = RightPaneSize::Full;
        assert!(press(&mut layout, '+'));
        assert_eq!(layout.pane_sizes().1, RightPaneSize::PreviewOnly);
        assert!(press(&mut layout, '-'));
        assert_eq!(layout.pane_sizes().1, RightPaneSize::Full);
    }

    #[test]
    fn fullscreen_left_pane_invalidates_right_hit_test_areas() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut layout = test_layout();
        let area = Rect::new(0, 0, 120, 40);

        // Render the two-pane layout so the right pane and its steps child record
        // their hit-test areas across the right half of the screen.
        layout.set_focus(FocusArea::Main);
        let mut buf = Buffer::empty(area);
        layout.render(area, &mut buf);
        assert!(
            !layout.right_pane.last_area().is_empty(),
            "right pane should have a recorded area after a normal render",
        );

        // Expand the left pane to full width: the right pane isn't drawn. Its
        // outer area *and* the child (steps/details/overview) areas that
        // `RightPane::handle_event` reads for scroll/focus must all be cleared,
        // otherwise hidden preview content keeps capturing mouse input.
        layout.set_focus(FocusArea::ContentPanel);
        layout.set_left_pane_size(LeftPaneSize::Full);
        let mut buf = Buffer::empty(area);
        layout.render(area, &mut buf);
        assert!(
            layout.right_pane.last_area().is_empty(),
            "hidden right pane must clear its outer hit-test area",
        );
        assert!(
            layout.right_pane.steps.last_area().is_empty(),
            "hidden right pane must clear its child (steps) hit-test area",
        );
    }

    #[test]
    fn left_pane_size_preserved_across_left_panel_focus() {
        let mut layout = test_layout();

        // Expanding while on ContentPanel, then moving between left panels must keep the
        // expanded size — only focusing the preview pane resets it.
        layout.set_focus(FocusArea::ContentPanel);
        layout.set_left_pane_size(LeftPaneSize::Full);
        layout.set_focus(FocusArea::FiltersPanel);
        assert_eq!(layout.left_pane_size(), LeftPaneSize::Full);
    }

    /// Number of currently-selectable Content tabs, probed through the public tab
    /// API: a trailing (hidden) tab can never be selected, so `set_selected(idx)`
    /// followed by reading `selected_index()` reveals whether `idx` is visible.
    fn tours_tab_visible(layout: &mut BrowserLayout) -> bool {
        let tabs = &mut layout.left_pane.content_panel.tabs;
        let restore = tabs.selected_index();
        tabs.set_selected(ContentTab::Tours.index());
        let visible = tabs.selected_index() == ContentTab::Tours.index();
        tabs.set_selected(restore);
        visible
    }

    #[test]
    fn tours_tab_single_repo_follows_login_state_parity() {
        // Parity: with exactly one repo checked, Tours visibility is governed
        // solely by login state (as before this change) — the new multi-repo gate
        // must not touch the single-repo path. We assert the visibility tracks
        // `logged_in` rather than hard-coding a token-dependent expectation, so the
        // test is stable regardless of the ambient sync config.
        let (mut layout, _root) = repo_layout();
        assert!(!layout.workspace.is_multi());
        layout.update_tours_tab_visibility();
        assert_eq!(
            tours_tab_visible(&mut layout),
            layout.logged_in,
            "single-repo Tours visibility must equal login state",
        );
    }

    #[test]
    fn tours_tab_hidden_in_multi_repo_even_if_selected() {
        let (mut layout, root_a) = repo_layout();
        let root_b = temp_repo_root();

        // Pretend Tours is the selected tab (as it would be for a logged-in user
        // browsing tours) so we exercise the graceful-fallback path when it hides.
        {
            let tabs = &mut layout.left_pane.content_panel.tabs;
            tabs.set_visible_count(3);
            tabs.set_selected(ContentTab::Tours.index());
            assert_eq!(tabs.selected_index(), ContentTab::Tours.index());
        }

        // Check a second repo: the workspace is now multi.
        layout.workspace.set_scope(&[root_a, root_b]).expect("set scope");
        assert!(layout.workspace.is_multi());

        layout.update_tours_tab_visibility();

        // Tours is hidden regardless of login state, and the selection has fallen
        // back off the now-hidden tab (reusing `set_visible_count`'s clamp).
        assert!(!tours_tab_visible(&mut layout), "multi-repo hides Tours");
        assert!(
            layout.left_pane.content_panel.tabs.selected_index() < ContentTab::Tours.index(),
            "selection fell back off the hidden Tours tab",
        );
    }

    #[test]
    fn status_bar_lists_all_repos_in_multi_repo_mode() {
        use codemark_core::engine::bookmark::Repo;

        let (mut layout, root_a) = repo_layout();
        let root_b = temp_repo_root();

        // Seed repo A's db with a decoy row (non-matching root) *first*, so the
        // matching row is not the first list entry — this confirms the lookup is
        // root-keyed, not list-position-based.
        {
            let db_a = layout.workspace.focus_db();
            db_a.upsert_repo(&Repo {
                id: "decoy".into(),
                repo_owner: "decoy-owner".into(),
                repo_name: "decoy-name".into(),
                origin_url: Some("https://example.com/decoy/decoy.git".into()),
                repo_root: "/nonexistent/decoy".into(),
                db_owner_email: "t@t.com".into(),
                db_owner_name: None,
                detected_at: "2024-01-01T00:00:00Z".into(),
            })
            .expect("seed decoy");
            db_a.upsert_repo(&Repo {
                id: "repo-a".into(),
                repo_owner: "alice".into(),
                repo_name: "repo-a".into(),
                origin_url: Some("https://example.com/alice/repo-a.git".into()),
                repo_root: root_a.to_string_lossy().into_owned(),
                db_owner_email: "t@t.com".into(),
                db_owner_name: None,
                detected_at: "2024-01-01T00:00:00Z".into(),
            })
            .expect("seed repo-a");
        }

        // Single repo: prefix is "Repo:" and the name comes from the matching
        // metadata row — not the decoy — proving root-keyed resolution.
        let single = layout.get_status_metadata();
        assert_eq!(single.spans[0].content.as_ref(), "Repo: ");
        assert_eq!(single.spans[1].content.as_ref(), "repo-a");

        // Check a second repo (no metadata → path-derived fallback name).
        layout.workspace.set_scope(&[root_a.clone(), root_b.clone()]).expect("set scope");
        assert!(layout.workspace.is_multi());

        let name_b = tabbed_panel::repo_display_name(&root_b);
        let multi = layout.get_status_metadata();
        assert_eq!(multi.spans[0].content.as_ref(), "Repos: ");
        assert_eq!(
            multi.spans[1].content.as_ref(),
            format!("repo-a, {name_b}"),
            "multi-repo label lists registered name then fallback name"
        );
    }

    // ---------------------------------------------------------------------
    // End-to-end multi-repo browse / select / delete (Task 6.2)
    //
    // These live in-crate (not in `tests/browser_e2e.rs`) on purpose: the
    // external e2e crate only sees the public API, and scoping *two* repos plus
    // reading a row's repo tag / Tours visibility / the owning db has no public
    // surface (`workspace`/`left_pane` are private). Rather than add permanent
    // public accessors purely for a test, the test runs in-crate where it can
    // drive real key events, render into a `TestBackend`, and assert on the
    // *real* merged panel items, the workspace scope, and each repo's db — exercising
    // the actual multi-repo path (`set_scope` -> `after_scope_change` ->
    // `refresh_all_panels`) with no new production surface. The seed/scope helpers
    // mirror what the multi-select Repos panel does at runtime.
    // ---------------------------------------------------------------------

    use codemark_core::engine::bookmark::{Bookmark, BookmarkHealth, Collection, Visibility};

    /// A minimal valid bookmark for seeding (mirrors the e2e harness's builder).
    fn e2e_bookmark(id: &str, query: &str, file_path: &str) -> Bookmark {
        Bookmark {
            id: id.to_string(),
            query: query.to_string(),
            language: "rust".to_string(),
            grammar_source: None,
            forked_from: None,
            branch: None,
            file_path: file_path.to_string(),
            content_hash: None,
            commit_hash: None,
            health: BookmarkHealth::Active,
            resolution_method: None,
            last_resolved_at: None,
            stale_since: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            created_by: None,
            current_resolution_id: None,
            repo_id: None,
            tags: Vec::new(),
            annotations: Vec::new(),
            comments: Vec::new(),
        }
    }

    /// A minimal private collection for seeding.
    fn e2e_collection(id: &str, name: &str) -> Collection {
        Collection {
            id: id.to_string(),
            name: name.to_string(),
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

    /// Build a temp repo on disk with an initialized db, seed one bookmark (+ a
    /// collection containing it), and write the bookmark's source file so live
    /// resolution succeeds and the preview renders real code. Returns the repo
    /// root (its tempdir is leaked so it outlives the test).
    fn seeded_repo(
        bookmark_id: &str,
        query: &str,
        rel_path: &str,
        source: &str,
        collection_id: &str,
        collection_name: &str,
    ) -> std::path::PathBuf {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let db = Database::create(&root.join(".codemark").join("codemark.db")).expect("init db");
        db.insert_bookmark(&e2e_bookmark(bookmark_id, query, rel_path)).expect("seed bookmark");
        db.insert_collection(&e2e_collection(collection_id, collection_name))
            .expect("seed collection");
        db.add_to_collection(collection_id, &[bookmark_id.to_string()])
            .expect("populate collection");
        // Seed the real source so live resolution succeeds (preview shows code,
        // not a machine-specific "could not load file" error).
        let full = root.join(rel_path);
        std::fs::create_dir_all(full.parent().unwrap()).expect("create source dir");
        std::fs::write(full, source).expect("write source file");
        std::mem::forget(dir);
        root
    }

    /// Render the layout into a fixed-size `TestBackend` and return the screen as
    /// a newline-joined string, matching the external e2e harness's helper.
    #[test]
    fn panes_release_their_focused_frame_while_a_dialog_is_open() {
        let mut layout = test_layout();
        layout.set_focus(FocusArea::ContentPanel);
        let corners = |layout: &BrowserLayout| render_layout(layout, 120, 32).matches('┏').count();
        assert_eq!(corners(&layout), 1, "the focused pane wears the only heavy frame");

        layout.dialog = Some(ConfirmDialog::new(
            "Delete Bookmark",
            "Delete bookmark?",
            DialogAction::DeleteBookmark { id: "missing-id".to_string(), repo_root: None },
        ));
        let frame = render_layout(&layout, 120, 32);
        assert_eq!(frame.matches('┏').count(), 1, "only the dialog is framed as focused:\n{frame}");
        let dialog_row = frame.lines().find(|line| line.contains('┏')).expect("dialog frame");
        assert!(dialog_row.contains("Delete Bookmark"), "the heavy frame is the dialog's");

        layout.dialog = None;
        assert_eq!(corners(&layout), 1, "closing the dialog gives the pane its frame back");
    }

    fn render_layout(layout: &BrowserLayout, width: u16, height: u16) -> String {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal.draw(|f| Component::render(layout, f.area(), f.buffer_mut())).expect("draw");
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multi_repo_browse_select_and_delete_end_to_end() {
        use crate::event::{Event, EventHandler, EventHandlerConfig};
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        // Two repos on disk, each with a distinct bookmark + collection.
        let root_a = seeded_repo(
            "bm-alpha",
            "fn alpha",
            "src/a.rs",
            "fn alpha() -> u8 { 1 }\n",
            "col-a",
            "AlphaTour",
        );
        let root_b = seeded_repo(
            "bm-beta",
            "fn beta",
            "src/b.rs",
            "fn beta() -> u8 { 2 }\n",
            "col-b",
            "BetaTour",
        );

        // Build the layout seeded on repo A via its normal constructor, then check
        // repo B too — the exact `set_scope` + `after_scope_change` the multi-select
        // Repos toggle drives at runtime (see `activate_context_selection`).
        let db_a = Database::open(&root_a.join(".codemark").join("codemark.db")).expect("open A");
        let handler = EventHandler::new(EventHandlerConfig::default()).expect("event handler");
        let mut layout = BrowserLayout::new(db_a, handler);
        layout.workspace.set_scope(&[root_a.clone(), root_b.clone()]).expect("scope both repos");
        layout.after_scope_change();

        // -- Assertion 2: multi-repo mode is active. --
        assert!(layout.workspace.is_multi(), "both repos checked => is_multi");

        // -- Assertion 1: the merged Bookmarks panel holds BOTH repos' bookmarks, --
        // -- each tagged with its owning repo (real panel items, not just pixels). --
        let bookmarks_pos = layout.tab_position(ContentTab::Bookmarks);
        let bookmarks: Vec<(String, Option<String>, Option<String>)> = layout
            .left_pane
            .content_panel
            .get_list_panel_mut(bookmarks_pos)
            .expect("bookmarks panel")
            .all_items()
            .iter()
            .map(|i| {
                (
                    i.text().to_string(),
                    i.repo_name().map(str::to_string),
                    i.repo_root().map(str::to_string),
                )
            })
            .collect();
        let a_row = bookmarks
            .iter()
            .find(|(_, _, root)| root.as_deref() == Some(&*root_a.to_string_lossy()))
            .expect("repo A's bookmark is in the merged list");
        let b_row = bookmarks
            .iter()
            .find(|(_, _, root)| root.as_deref() == Some(&*root_b.to_string_lossy()))
            .expect("repo B's bookmark is in the merged list");
        // Each row is tagged with its repo's display name (dir file_name).
        assert_eq!(a_row.1.as_deref(), root_a.file_name().and_then(|n| n.to_str()));
        assert_eq!(b_row.1.as_deref(), root_b.file_name().and_then(|n| n.to_str()));

        // Both repo names surface in the rendered list too (multi-repo replaces the
        // author metadata with the bare repo name on each row).
        let name_a = root_a.file_name().unwrap().to_string_lossy().to_string();
        let name_b = root_b.file_name().unwrap().to_string_lossy().to_string();
        let screen = render_layout(&layout, 120, 32);
        assert!(
            screen.contains(&name_a) && screen.contains(&name_b),
            "both repo names should be visible in the merged list; got:\n{screen}"
        );

        // -- Assertion 3: selecting repo B's bookmark resolves against repo B's db. --
        // Pin the selection to B's row by its stable id and enter the Content panel,
        // then drive the synchronous preview the real focus-enter path uses.
        layout.set_focus(FocusArea::ContentPanel);
        // Select the Bookmarks *tab*, not just its panel: the right pane renders
        // the active tab, so under a Collections-first order (the shipped default,
        // which this test picks up when no sandboxed config overrides it) the
        // bookmark preview would otherwise never be shown.
        layout.left_pane.content_panel.tabs.set_selected(bookmarks_pos);
        layout.sync_steps_tab_label();
        assert!(
            layout
                .left_pane
                .content_panel
                .get_list_panel_mut(bookmarks_pos)
                .expect("bookmarks panel")
                .select_by_user_data("bm-beta"),
            "repo B's bookmark row must be selectable by id"
        );
        layout.preview_content_item(ContentTab::Bookmarks, "bm-beta");
        let preview = render_layout(&layout, 120, 32);
        assert!(
            preview.contains("src/b.rs") && preview.contains("fn beta"),
            "selecting repo B's bookmark should preview B's file/code; got:\n{preview}"
        );

        // -- Assertion 4: the Tours tab is hidden in multi-repo mode. --
        // (Independent of login state — see `update_tours_tab_visibility`.)
        assert!(!tours_tab_visible(&mut layout), "multi-repo hides the Tours tab");

        // -- Assertion 5: delete targets the OWNING repo (B), leaving A untouched. --
        // Drive the real key flow: 'd' opens the confirm dialog, → selects Confirm,
        // Enter performs the delete against the selected row's db (repo B).
        assert!(
            layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))),
            "'d' on a bookmark opens the delete-confirm dialog"
        );
        // The dialog captures input; move focus onto Confirm, then press Enter.
        layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)));
        layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(!layout.has_active_dialog(), "dialog closes after confirming the delete");

        // Repo B lost its bookmark; repo A's is untouched — proving the delete was
        // routed to the selected row's owning db, not the focus repo.
        let db_b = Database::open(&root_b.join(".codemark").join("codemark.db")).expect("reopen B");
        let db_a2 =
            Database::open(&root_a.join(".codemark").join("codemark.db")).expect("reopen A");
        assert!(
            db_b.get_bookmark("bm-beta").expect("query B").is_none(),
            "repo B's bookmark should be deleted"
        );
        assert!(
            db_a2.get_bookmark("bm-alpha").expect("query A").is_some(),
            "repo A's bookmark must be untouched by a delete targeting repo B"
        );
    }
    struct CleanupGuard {
        registry: rusqlite::Connection,
        roots: Vec<String>,
    }
    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            for root in &self.roots {
                let _ = self.registry.execute(
                    "DELETE FROM known_repos WHERE repo_root = ?1",
                    rusqlite::params![root],
                );
            }
        }
    }

    #[test]
    fn o_on_repos_tab_opens_the_selected_repo_root() {
        let (mut layout, root) = repo_layout();
        // A repo-local `[open] repo` must be ignored: a cloned repo can't pick
        // the program `o` runs (only the global config can).
        std::fs::write(
            root.join(".codemark").join("config.toml"),
            "[open]\nrepo = \"myeditor --dir {DIR}\"\n",
        )
        .expect("write config");
        let root_str = root.to_string_lossy().into_owned();

        assert_eq!(
            ContextTab::from_index(layout.left_pane.context_panel.tabs.selected_index()),
            Some(ContextTab::Repos)
        );
        let panel = layout
            .left_pane
            .context_panel
            .get_list_panel_mut(ContextTab::Repos.index())
            .expect("repos panel");
        panel.set_items(vec![PanelItem::new("repo").user_data(root_str.as_str())]);
        assert!(panel.select_by_user_data(&root_str));
        layout.set_focus(FocusArea::ContextPanel);

        layout.open_in_editor();

        let cmd = layout.take_pending_command().expect("repo open command");
        assert_ne!(cmd.program, "myeditor", "repo-local opener must be ignored");
        assert_eq!(cmd.cwd.as_deref(), Some(root_str.as_str()));
    }

    #[test]
    fn checked_repos_keep_checkmark_after_panel_refresh() {
        // Regression: build_repo_items only marks the focus repo `.active(true)`,
        // so a panel rebuild via set_items wiped every other checked repo's
        // checkmark. restore_active_repos re-activates all checked repos after
        // every rebuild so the multi-select state survives refresh.
        let root_a = temp_repo_root();
        let root_b = temp_repo_root();

        // Register both repos in the layout's registry so they appear in the
        // Repos panel (build_repo_items reads from the registry).
        let db = Database::open(&root_a.join(".codemark").join("codemark.db")).expect("open A");
        let handler = EventHandler::new(EventHandlerConfig::default()).expect("handler");
        let mut layout = BrowserLayout::new(db, handler);

        // Guard ensures cleanup runs even if assertions below panic.
        let _guard = CleanupGuard {
            registry: codemark_core::storage::registry::open_registry().expect("open registry"),
            roots: vec![
                root_a.to_string_lossy().into_owned(),
                root_b.to_string_lossy().into_owned(),
            ],
        };

        for root in [&root_a, &root_b] {
            codemark_core::storage::registry::upsert_repo(
                &layout.registry,
                &codemark_core::storage::registry::RepoUpsert {
                    id: &format!("test-cm-{}", root.file_name().unwrap().to_string_lossy()),
                    repo_owner: "owner",
                    repo_name: root.file_name().unwrap().to_str().unwrap(),
                    origin_url: None,
                    repo_root: &root.to_string_lossy(),
                    db_owner_email: "test@example.com",
                    db_owner_name: None,
                    server_url: None,
                    default_username: None,
                },
            )
            .expect("register repo");
        }

        // Check both repos — the exact set_scope + after_scope_change path the
        // multi-select Repos toggle drives at runtime.
        layout.workspace.set_scope(&[root_a.clone(), root_b.clone()]).expect("scope both");
        layout.after_scope_change();

        // Both test repos must show as active (checked) in the Repos panel.
        // (The global registry may hold many repos from the dev machine —
        // filter to just the two we registered by their root path.)
        let root_a_str = root_a.to_string_lossy().to_string();
        let root_b_str = root_b.to_string_lossy().to_string();
        let panel = layout
            .left_pane
            .context_panel
            .get_list_panel_mut(ContextTab::Repos.index())
            .expect("repos panel");
        let active_a = panel
            .all_items()
            .iter()
            .find(|i| i.user_data.as_deref() == Some(&root_a_str))
            .expect("repo A row exists")
            .is_active();
        let active_b = panel
            .all_items()
            .iter()
            .find(|i| i.user_data.as_deref() == Some(&root_b_str))
            .expect("repo B row exists")
            .is_active();
        assert!(active_a, "repo A (focus) must be checked after refresh");
        assert!(active_b, "repo B must be checked after refresh — this is the regression");

        // Uncheck repo B — only repo A should be active after refresh.
        layout.workspace.set_scope(std::slice::from_ref(&root_a)).expect("scope A only");
        layout.after_scope_change();

        let active_b = layout
            .left_pane
            .context_panel
            .get_list_panel_mut(ContextTab::Repos.index())
            .expect("repos panel")
            .all_items()
            .iter()
            .find(|i| i.user_data.as_deref() == Some(&root_b.to_string_lossy()))
            .expect("repo B row exists")
            .is_active();

        assert!(!active_b, "unchecking repo B must clear its checkmark after refresh");
    }

    /// A layout over a seeded repo holding one collection (`StartupTour`) with
    /// a single resolvable bookmark.
    fn startup_layout() -> BrowserLayout {
        let root = seeded_repo(
            "bm-start",
            "fn start",
            "src/start.rs",
            "fn start() -> u8 { 1 }\n",
            "col-start",
            "StartupTour",
        );
        let db = Database::open(&root.join(".codemark").join("codemark.db")).expect("open db");
        let handler = EventHandler::new(EventHandlerConfig::default()).expect("handler");
        BrowserLayout::new(db, handler)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_collection_enters_its_steps() {
        let mut layout = startup_layout();
        layout.open_collection("StartupTour").expect("collection opens");

        assert_eq!(layout.content_tab(), Some(ContentTab::Collections));
        assert_eq!(layout.focus(), FocusArea::Main);
        assert_eq!(layout.right_pane.active_tour_name.as_deref(), Some("StartupTour"));
        assert!(!layout.right_pane.overview_active, "steps flow, not the overview");
    }

    /// [`startup_layout`] with `bm-second` as step 2 of `StartupTour`, a
    /// bookmark in no collection (`bm-loner`), and the Bookmarks list focused
    /// on `selected`. `extra` names further collections holding `bm-second`.
    fn go_to_collection_layout(selected: &str, extra: &[(&str, &str)]) -> BrowserLayout {
        let mut layout = startup_layout();
        for id in ["bm-second", "bm-loner"] {
            layout
                .db()
                .insert_bookmark(&e2e_bookmark(id, &format!("fn {id}"), "src/start.rs"))
                .expect("seed bookmark");
        }
        layout.db().add_to_collection("col-start", &["bm-second".into()]).expect("add step");
        for (id, name) in extra {
            layout.db().insert_collection(&e2e_collection(id, name)).expect("seed collection");
            layout.db().add_to_collection(id, &["bm-second".into()]).expect("add step");
        }
        layout.refresh_all_panels();
        let bookmarks = layout.tab_position(ContentTab::Bookmarks);
        layout.left_pane.content_panel.tabs.set_selected(bookmarks);
        let panel = layout.left_pane.content_panel.active_panel_mut().expect("bookmarks list");
        assert!(panel.select_by_user_data(selected), "{selected} is listed");
        let _ = panel.take_selection_change();
        layout.set_focus(FocusArea::ContentPanel);
        layout
    }

    fn press_key(layout: &mut BrowserLayout, code: ratatui::crossterm::event::KeyCode) -> bool {
        use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
        layout.handle_event(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    /// `g` on a bookmark in one collection opens that collection on the
    /// bookmark's step, with the Collections row selected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn g_opens_the_bookmarks_only_collection_on_its_step() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = go_to_collection_layout("bm-second", &[]);
        assert!(press_key(&mut layout, KeyCode::Char('g')));

        assert!(layout.collection_picker.is_none(), "no choice to make");
        assert_eq!(layout.content_tab(), Some(ContentTab::Collections));
        assert_eq!(layout.focus(), FocusArea::Main);
        assert_eq!(layout.right_pane.active_tour_name.as_deref(), Some("StartupTour"));
        assert!(!layout.right_pane.overview_active, "steps flow, not the overview");
        assert_eq!(layout.right_pane.pager_current, 1, "opened on the bookmark's step");
        let selected = layout
            .left_pane
            .content_panel
            .active_panel()
            .and_then(|p| p.selected())
            .and_then(|i| i.user_data.clone());
        assert_eq!(selected.as_deref(), Some("col-start"), "Collections row selected");
    }

    /// `g` also works on a bookmark opened on its own in the preview.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn g_from_a_previewed_bookmark_opens_its_collection() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = go_to_collection_layout("bm-second", &[]);
        press_key(&mut layout, KeyCode::Enter);
        assert_eq!(layout.focus(), FocusArea::Main);
        assert_eq!(layout.right_pane.active_bookmark_id.as_deref(), Some("bm-second"));

        assert!(press_key(&mut layout, KeyCode::Char('g')));
        assert_eq!(layout.content_tab(), Some(ContentTab::Collections));
        assert_eq!(layout.right_pane.active_tour_name.as_deref(), Some("StartupTour"));
        assert_eq!(layout.right_pane.pager_current, 1, "opened on the bookmark's step");
    }

    /// A `/` filter hiding the destination row is lifted so `g` leaves the
    /// collection highlighted, not whichever row the filter left selected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn g_reveals_a_collection_row_hidden_by_a_filter() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = go_to_collection_layout("bm-second", &[]);
        let collections = layout.tab_position(ContentTab::Collections);
        layout
            .left_pane
            .content_panel
            .get_list_panel_mut(collections)
            .expect("collections list")
            .set_filter("no-such-collection");

        assert!(press_key(&mut layout, KeyCode::Char('g')));
        let panel = layout.left_pane.content_panel.active_panel().expect("collections list");
        assert_eq!(
            panel.selected().and_then(|i| i.user_data.clone()).as_deref(),
            Some("col-start")
        );
        assert_eq!(layout.right_pane.active_tour_name.as_deref(), Some("StartupTour"));
    }

    /// The jump from Bookmarks flags the tab switch, so the event loop drops
    /// the pane's stored `/` filter instead of applying it to collections.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn g_flags_the_tab_switch_to_clear_the_pane_filter() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = go_to_collection_layout("bm-second", &[]);
        let _ = layout.take_filter_targets_to_clear();
        press_key(&mut layout, KeyCode::Char('g'));
        assert!(layout.take_filter_targets_to_clear().contains(&"panel3"));
    }

    /// An untagged bookmark row (single repo) still selects a repo-tagged
    /// collection row of the focused repo, as collection search results are.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn g_selects_a_repo_tagged_collection_row_from_an_untagged_bookmark() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = go_to_collection_layout("bm-second", &[]);
        let root = db_repo_root(layout.db()).expect("repo root");
        let collections = layout.tab_position(ContentTab::Collections);
        layout.left_pane.content_panel.get_list_panel_mut(collections).unwrap().set_items(vec![
            PanelItem::new("OtherTour").user_data("col-other").repo("repo", root.clone()),
            PanelItem::new("StartupTour").user_data("col-start").repo("repo", root),
        ]);
        // A fresh single-repo layout builds untagged bookmark rows.
        let panel = layout.left_pane.content_panel.active_panel_mut().expect("bookmarks list");
        panel.set_items(vec![PanelItem::new("src/start.rs").user_data("bm-second")]);
        assert!(panel.select_by_user_data("bm-second"));
        let _ = panel.take_selection_change();
        press_key(&mut layout, KeyCode::Char('g'));
        let panel = layout.left_pane.content_panel.active_panel().expect("collections list");
        assert_eq!(
            panel.selected().and_then(|i| i.user_data.clone()).as_deref(),
            Some("col-start")
        );
        // Found in place: the list (standing in for search results) wasn't
        // cleared and rebuilt to reveal it.
        assert!(
            panel.all_items().iter().any(|i| i.user_data.as_deref() == Some("col-other")),
            "the shown rows were kept"
        );
    }

    /// A semantic search still running when `g` jumps is dropped, so its late
    /// result can't pull the view back, and its spinner stops.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn g_drops_a_pending_semantic_search() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = go_to_collection_layout("bm-second", &[]);
        let request = layout.active_search_request;
        layout.pending_user_search = Some((request, ContentTab::Bookmarks));
        layout.left_pane.search.set_loading(true);
        press_key(&mut layout, KeyCode::Char('g'));
        assert!(layout.pending_user_search.is_none());
        assert_ne!(layout.active_search_request, request, "late result is stale");
        assert!(!layout.left_pane.search.is_loading());
    }

    /// The orphan tag survives narrowing the Bookmarks list, by a tag filter
    /// (`update_tours_collections`) or a search (`build_bookmark_search_items`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn orphan_tags_survive_tag_filters_and_search() {
        let mut layout = go_to_collection_layout("bm-loner", &[]);
        for id in ["bm-loner", "bm-second"] {
            layout
                .db()
                .insert_tag(&codemark_core::engine::bookmark::Tag {
                    bookmark_id: id.into(),
                    tag: "shared".into(),
                    added_at: "2026-01-01T00:00:00Z".into(),
                    added_by: None,
                })
                .expect("tag bookmark");
        }
        let orphans = |items: &[PanelItem]| -> Vec<(String, bool)> {
            let mut rows: Vec<_> = items
                .iter()
                .map(|i| (i.user_data.clone().unwrap_or_default(), i.is_orphan()))
                .collect();
            rows.sort();
            rows
        };
        let expected = vec![("bm-loner".to_string(), true), ("bm-second".to_string(), false)];

        // Tag filter.
        let tags = layout.left_pane.filters_panel.get_list_panel_mut(0).expect("tags list");
        tags.set_items(vec![PanelItem::new("shared").user_data("shared")]);
        tags.activate_by_user_data("shared");
        layout.update_tours_collections();
        let bookmarks = layout.tab_position(ContentTab::Bookmarks);
        let items =
            layout.left_pane.content_panel.get_list_panel_mut(bookmarks).unwrap().all_items();
        assert_eq!(orphans(items), expected, "tag-filtered rows");

        // Search results.
        let root = db_repo_root(layout.db()).expect("repo root");
        let hits: Vec<_> = ["bm-loner", "bm-second"]
            .iter()
            .map(|id| crate::event::BookmarkHit {
                repo_name: "repo".into(),
                repo_root: root.clone(),
                bookmark: layout.db().get_bookmark(id).unwrap().unwrap(),
            })
            .collect();
        let items = BrowserLayout::build_bookmark_search_items(
            &hits,
            &layout.bookmark_live_health,
            &layout.workspace,
        );
        assert_eq!(orphans(&items), expected, "search rows");
    }

    /// `g` on a bookmark in several collections asks which one; the pick opens
    /// it on the bookmark's step. Esc closes the picker without moving.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn g_asks_which_collection_when_there_are_several() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = go_to_collection_layout("bm-second", &[("col-another", "AnotherTour")]);

        press_key(&mut layout, KeyCode::Char('g'));
        assert!(layout.collection_picker.is_some(), "picker opened");
        assert!(layout.has_active_dialog(), "and is modal");
        press_key(&mut layout, KeyCode::Esc);
        assert!(layout.collection_picker.is_none());
        assert_eq!(layout.content_tab(), Some(ContentTab::Bookmarks), "cancel stays put");

        press_key(&mut layout, KeyCode::Char('g'));
        // Listed by name: AnotherTour, then StartupTour.
        press_key(&mut layout, KeyCode::Char('j'));
        press_key(&mut layout, KeyCode::Enter);
        assert!(layout.collection_picker.is_none());
        assert_eq!(layout.content_tab(), Some(ContentTab::Collections));
        assert_eq!(layout.right_pane.active_tour_name.as_deref(), Some("StartupTour"));
        assert_eq!(layout.right_pane.pager_current, 1, "opened on the bookmark's step");
    }

    /// `g` on an orphan says so and stays on the Bookmarks list.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn g_on_an_orphan_bookmark_notifies() {
        use ratatui::crossterm::event::KeyCode;
        let mut layout = go_to_collection_layout("bm-loner", &[]);
        assert!(press_key(&mut layout, KeyCode::Char('g')));
        assert!(layout.collection_picker.is_none());
        assert_eq!(layout.content_tab(), Some(ContentTab::Bookmarks));
        assert_eq!(layout.focus(), FocusArea::ContentPanel);
        let message = layout.pending_notification.as_ref().map(|n| format!("{n:?}"));
        assert!(message.as_deref().is_some_and(|m| m.contains("no collection")), "{message:?}");
    }

    /// [`startup_layout`] with a second step (`bm-second`) in `StartupTour`
    /// and a bookmark in no collection (`bm-loner`), showing the overview
    /// with focus on it.
    fn routing_layout() -> BrowserLayout {
        let mut layout = startup_layout();
        for id in ["bm-second", "bm-loner"] {
            layout
                .db()
                .insert_bookmark(&e2e_bookmark(id, &format!("fn {id}"), "src/start.rs"))
                .expect("seed bookmark");
        }
        layout.db().add_to_collection("col-start", &["bm-second".into()]).expect("add step");
        layout.set_focus(FocusArea::ContentPanel);
        let area = Rect::new(0, 0, 160, 40);
        layout.render(area, &mut Buffer::empty(area));
        assert!(layout.right_pane.overview_active, "collection overview shown");
        layout.set_focus(FocusArea::Main);
        // The overview rendered before the extra step was seeded (and with
        // whatever template is cached on disk), so give it the step links
        // directly; the shipped template's links are covered in core.
        layout.right_pane.overview.set_markdown(
            "- [`start.rs`](codemark://bookmark/bm-start)\n- [`start.rs`](codemark://bookmark/bm-secon)\n",
        );
        layout
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enter_on_an_overview_step_link_opens_that_step() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut layout = routing_layout();
        let press = |layout: &mut BrowserLayout, code| {
            layout.handle_event(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
        };
        // `N` focuses the last link: step 2.
        press(&mut layout, KeyCode::Char('N'));
        assert!(press(&mut layout, KeyCode::Enter));

        assert!(!layout.right_pane.overview_active, "entered the collection");
        assert_eq!(layout.right_pane.active_tour_name.as_deref(), Some("StartupTour"));
        assert_eq!(layout.right_pane.pager_current, 1, "opened on the linked step");
        assert_eq!(layout.focus(), FocusArea::Main);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clicking_an_overview_step_link_opens_that_step() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut layout = routing_layout();
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        layout.render(area, &mut buf);
        // The second `start.rs` drawn in the overview is step 2's link.
        let overview = layout.right_pane.overview.last_area();
        let (column, row) = (overview.top()..overview.bottom())
            .filter_map(|y| {
                let line: String = (overview.left()..overview.right())
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect();
                line.find("start.rs").map(|x| (overview.left() + x as u16, y))
            })
            .nth(1)
            .expect("second step link drawn");
        for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)]
        {
            layout.handle_event(&Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }));
        }

        assert!(!layout.right_pane.overview_active, "entered the collection");
        assert_eq!(layout.right_pane.active_tour_name.as_deref(), Some("StartupTour"));
        assert_eq!(layout.right_pane.pager_current, 1, "opened on the linked step");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_collection_route_opens_its_overview_and_selects_its_row() {
        let mut layout = routing_layout();
        layout.db().insert_collection(&e2e_collection("col-other", "OtherTour")).expect("seed");
        layout.refresh_all_panels();
        layout.navigate(&crate::route::Route::Collection("col-other".into()));

        assert!(layout.pending_notification.is_none(), "{:?}", layout.pending_notification);
        assert!(layout.right_pane.overview_active);
        assert_eq!(layout.right_pane.active_collection_id.as_deref(), Some("col-other"));
        let landed = Some((ContentTab::Collections, "col-other".to_string()));
        assert_eq!(layout.content_selection(), landed, "the list highlights the destination");
        assert_eq!(layout.previewed_selection, landed, "returning to the list doesn't re-preview");
        let moved = layout
            .left_pane
            .content_panel
            .active_panel_mut()
            .and_then(|panel| panel.take_selection_change());
        assert_eq!(moved, None, "the cursor move was consumed, not left to re-preview");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_route_to_a_bookmark_outside_the_collection_opens_it_alone() {
        let mut layout = routing_layout();
        layout.navigate(&crate::route::Route::Bookmark("bm-loner".into()));

        assert!(layout.pending_notification.is_none(), "{:?}", layout.pending_notification);
        assert!(!layout.right_pane.overview_active);
        assert_eq!(layout.right_pane.active_tour_name, None);
        assert_eq!(layout.right_pane.active_bookmark_id.as_deref(), Some("bm-loner"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_step_route_keeps_the_shown_collection_when_names_collide() {
        let mut layout = routing_layout();
        // Another collection by the same name, holding the linked bookmark
        // too. The overview on screen is `col-start`'s.
        layout.db().insert_collection(&e2e_collection("col-dup", "StartupTour")).expect("dup");
        layout.db().add_to_collection("col-dup", &["bm-second".into()]).expect("dup step");
        layout.navigate(&crate::route::Route::Bookmark("bm-second".into()));

        assert!(!layout.right_pane.overview_active, "entered the collection");
        assert_eq!(layout.right_pane.pager_total, 2, "col-start's two steps, not col-dup's one");
        assert_eq!(layout.right_pane.pager_current, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_step_route_inside_an_entered_collection_pages_to_the_step() {
        let mut layout = routing_layout();
        layout.navigate(&crate::route::Route::Bookmark("bm-second".into()));
        assert_eq!(layout.right_pane.pager_current, 1);

        layout.navigate(&crate::route::Route::Bookmark("bm-start".into()));
        assert!(!layout.right_pane.overview_active);
        assert_eq!(layout.right_pane.active_tour_name.as_deref(), Some("StartupTour"));
        assert_eq!(layout.right_pane.pager_current, 0, "paged back to step 1");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn following_a_route_collapses_expanded_details() {
        let mut layout = routing_layout();
        layout.details_pane_size = DetailsPaneSize::Full;
        layout.navigate(&crate::route::Route::Bookmark("bm-loner".into()));

        assert_eq!(layout.details_pane_size, DetailsPaneSize::Regular, "the preview is visible");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ambiguous_route_prefix_notifies_instead_of_opening_a_step() {
        let mut layout = routing_layout();
        // `bm-s` matches both steps, `bm-start` and `bm-second`.
        layout.navigate(&crate::route::Route::Bookmark("bm-s".into()));

        assert!(layout.right_pane.overview_active, "still on the overview");
        let note = layout.pending_notification.as_ref().expect("a notification");
        assert!(note.message.contains("ambiguous"), "{}", note.message);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn following_a_route_cancels_an_earlier_preview() {
        let mut layout = routing_layout();
        let stale_request = layout.active_preview_request;
        layout.navigate(&crate::route::Route::Bookmark("bm-loner".into()));

        assert_ne!(
            layout.active_preview_request, stale_request,
            "a preview started before the jump must not land on top of it"
        );
        assert!(layout.pending_preview.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_route_that_does_not_resolve_notifies_and_stays_put() {
        let mut layout = routing_layout();
        layout.navigate(&crate::route::Route::Bookmark("nope-nope".into()));

        assert!(layout.right_pane.overview_active, "still on the overview");
        let note = layout.pending_notification.as_ref().expect("a notification");
        assert!(!note.success);
        assert!(note.message.contains("nope-nope"), "{}", note.message);
    }

    /// Clicking back into the terminal sends `FocusGained` before the click,
    /// and its panel rebuild used to enter the previewed collection's steps,
    /// so the overview (and the link being cycled with `n`) vanished.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refocus_keeps_collection_overview_and_its_focused_link() {
        use codemark_core::engine::bookmark::{CollectionLink, CollectionLinkKind};
        use ratatui::crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        let mut layout = startup_layout();
        layout
            .db()
            .insert_collection_link(&CollectionLink {
                id: "link-1".into(),
                collection_id: "col-start".into(),
                kind: CollectionLinkKind::Issue,
                label: "#1".into(),
                url: "https://example.com/issues/1".into(),
                sort_order: 0,
                added_at: "2026-01-01T00:00:00Z".into(),
                added_by: None,
            })
            .expect("seed link");
        layout.set_focus(FocusArea::ContentPanel);
        assert_eq!(layout.content_tab(), Some(ContentTab::Collections));
        let area = Rect::new(0, 0, 160, 40);
        let render = |layout: &BrowserLayout| layout.render(area, &mut Buffer::empty(area));
        render(&layout);
        assert!(layout.right_pane.overview_active, "collection overview shown");

        // Focus the overview with a click, then focus its link with `n`.
        let right = layout.right_pane.last_area();
        layout.handle_event(&Event::FocusGained);
        layout.handle_event(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: right.x + right.width / 2,
            row: right.y + right.height / 2,
            modifiers: KeyModifiers::NONE,
        }));
        render(&layout);
        assert_eq!(layout.focus(), FocusArea::Main);
        assert!(layout.right_pane.overview_active, "a click keeps the overview");
        layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)));
        assert_eq!(layout.right_pane.overview.focused_link(), Some(0));

        // Leave the terminal and come back: still the overview, same link.
        layout.handle_event(&Event::FocusGained);
        render(&layout);
        assert!(layout.right_pane.overview_active, "a refocus keeps the overview");
        assert_eq!(layout.right_pane.overview.focused_link(), Some(0));
    }

    /// `/` on the right pane searches the focused preview: while the search
    /// is active `n` cycles matches, `}` still cycles links, and clearing the
    /// query gives `n` back to the links.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slash_searches_the_focused_preview_and_takes_over_n() {
        use codemark_core::engine::bookmark::{CollectionLink, CollectionLinkKind};
        use ratatui::crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        let mut layout = startup_layout();
        layout
            .db()
            .insert_collection_link(&CollectionLink {
                id: "link-1".into(),
                collection_id: "col-start".into(),
                kind: CollectionLinkKind::Issue,
                label: "#1".into(),
                url: "https://example.com/issues/1".into(),
                sort_order: 0,
                added_at: "2026-01-01T00:00:00Z".into(),
                added_by: None,
            })
            .expect("seed link");
        layout.set_focus(FocusArea::ContentPanel);
        let area = Rect::new(0, 0, 160, 40);
        let render = |layout: &BrowserLayout| layout.render(area, &mut Buffer::empty(area));
        render(&layout);
        let right = layout.right_pane.last_area();
        layout.handle_event(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: right.x + right.width / 2,
            row: right.y + right.height / 2,
            modifiers: KeyModifiers::NONE,
        }));
        render(&layout);
        assert_eq!(layout.focus(), FocusArea::Main);
        assert!(layout.right_pane.overview_active);

        // What the event loop does around `/`: the query reaches the preview
        // while typing, and stays once Enter leaves the filter bar.
        layout.enter_filter_mode();
        layout.apply_filter("startuptour");
        layout.exit_filter_mode();
        layout.apply_filter("startuptour");
        assert!(layout.right_pane.search_active());
        assert!(layout.right_pane.overview.search_current().is_some());
        assert!(
            layout.right_pane.steps.get_step_preview().is_some_and(|p| !p.search_active()),
            "only the focused preview searches"
        );

        let press = |layout: &mut BrowserLayout, c: char| {
            layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
        };
        press(&mut layout, 'n');
        assert_eq!(layout.right_pane.overview.focused_link(), None, "n cycles matches");
        press(&mut layout, '}');
        assert_eq!(layout.right_pane.overview.focused_link(), Some(0), "}} cycles links");

        // Esc clears the stored query; the loop then applies the empty one.
        layout.apply_filter("");
        assert!(!layout.right_pane.search_active());

        // A click while typing moves the focus the bar returns to, so the
        // per-frame filter no longer reaches the preview: cancelling clears
        // it explicitly.
        layout.enter_filter_mode();
        layout.apply_filter("startuptour");
        assert!(layout.right_pane.search_active());
        layout.set_focus(FocusArea::ContentPanel);
        layout.clear_preview_search();
        layout.exit_filter_mode();
        assert!(!layout.right_pane.overview.search_active());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn esc_leaves_the_query_tab_column_cursor_before_the_search() {
        let mut layout = startup_layout();
        layout.set_focus(FocusArea::Main);
        layout.right_pane.overview_active = false;
        layout.right_pane.focus_steps();
        layout.right_pane.steps.tabs.set_selected(2);
        let query = layout.right_pane.steps.get_query_preview_mut().expect("query tab");
        query.set_code("(function_item name: (identifier))".into());
        let area = Rect::new(0, 0, 160, 40);
        layout.render(area, &mut Buffer::empty(area));
        layout.apply_filter("identifier");
        // The jump put the Query tab's column cursor on the match: the
        // global Esc must leave it to the preview, not clear the search.
        assert!(layout.preview_wants_esc());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_unknown_collection_is_an_error_and_keeps_state() {
        let mut layout = startup_layout();
        let focus = layout.focus();
        let tab = layout.content_tab();
        let tour = layout.right_pane.active_tour_name.clone();
        let err = layout.open_collection("Nope").unwrap_err();
        assert!(err.contains("Nope"), "error names the collection: {err}");
        assert_eq!(layout.focus(), focus);
        assert_eq!(layout.content_tab(), tab);
        assert_eq!(layout.right_pane.active_tour_name, tour);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn collection_with_layout_combines() {
        use crate::startup::StartupLayout;

        let cases = [
            (
                StartupLayout::Code,
                FocusArea::Main,
                (LeftPaneSize::Regular, RightPaneSize::PreviewOnly, DetailsPaneSize::Regular),
            ),
            (
                StartupLayout::Preview,
                FocusArea::Main,
                (LeftPaneSize::Regular, RightPaneSize::Full, DetailsPaneSize::Regular),
            ),
            (
                StartupLayout::Details,
                FocusArea::Main,
                (LeftPaneSize::Regular, RightPaneSize::Regular, DetailsPaneSize::Full),
            ),
            (
                StartupLayout::List,
                FocusArea::ContentPanel,
                (LeftPaneSize::Full, RightPaneSize::Regular, DetailsPaneSize::Regular),
            ),
            (
                StartupLayout::Default,
                FocusArea::Main,
                (LeftPaneSize::Regular, RightPaneSize::Regular, DetailsPaneSize::Regular),
            ),
        ];
        for (startup, focus, sizes) in cases {
            let mut layout = startup_layout();
            layout.open_collection("StartupTour").expect("collection opens");
            layout.apply_layout(startup);
            assert_eq!(layout.focus(), focus, "{startup} focus");
            assert_eq!(layout.pane_sizes(), sizes, "{startup} pane sizes");
            assert_eq!(
                layout.right_pane.active_tour_name.as_deref(),
                Some("StartupTour"),
                "{startup} keeps the collection open"
            );
            assert!(
                !layout.right_pane.overview_active,
                "{startup} keeps the steps, not the overview"
            );
            if startup == StartupLayout::Details {
                assert_eq!(layout.right_pane.focused, RightPaneFocus::Details);
            }
        }
    }

    #[test]
    fn layout_without_collection_applies_to_default_view() {
        use crate::startup::StartupLayout;

        let mut layout = test_layout();
        layout.apply_layout(StartupLayout::Code);
        assert_eq!(layout.focus(), FocusArea::Main);
        assert_eq!(layout.pane_sizes().1, RightPaneSize::PreviewOnly);

        // An empty database starts on the repo picker; `list` must still
        // widen the content list, not the picker.
        let mut layout = test_layout();
        assert_eq!(layout.focus(), FocusArea::ContextPanel);
        layout.apply_layout(StartupLayout::List);
        assert_eq!(layout.focus(), FocusArea::ContentPanel);
        assert_eq!(layout.pane_sizes().0, LeftPaneSize::Full);
    }

    // ---------------------------------------------------------------------
    // Live refresh: writes another process commits to the database rebuild the
    // panels (via `PRAGMA data_version` + `content_version`), debounced and
    // deferred while the user is busy. Time is moved
    // forward by backdating the debounce instants (`elapse`), not by sleeping.
    // ---------------------------------------------------------------------

    /// Ids listed on the Collections tab.
    fn listed_collection_ids(layout: &mut BrowserLayout) -> Vec<String> {
        let pos = layout.tab_position(ContentTab::Collections);
        layout
            .left_pane
            .content_panel
            .get_list_panel_mut(pos)
            .expect("collections panel")
            .all_items()
            .iter()
            .filter_map(|i| i.user_data.clone())
            .collect()
    }

    /// Commit a collection through a second connection, as the CLI would.
    fn external_insert(root: &std::path::Path, id: &str) -> Database {
        let other = Database::open(&root.join(".codemark").join("codemark.db")).expect("open");
        other.insert_collection(&e2e_collection(id, id)).expect("insert");
        other
    }

    /// Commit to a table no view shows through a second connection, as the
    /// inbox worker or an agent heartbeat does. (A `SET x = x` update writes
    /// nothing: SQLite skips unchanged pages, so `data_version` stays put.)
    fn bookkeeping_commit(root: &std::path::Path) {
        let other = Database::open(&root.join(".codemark").join("codemark.db")).expect("open");
        let session = codemark_core::engine::agent::AgentSession::new("pi", None);
        other.insert_agent_session(&session).expect("bookkeeping write");
    }

    fn tick(layout: &mut BrowserLayout) {
        layout.handle_event(&crate::event::Event::Tick);
    }

    /// Pretend `by` has passed since the last input and the pending write.
    fn elapse(layout: &mut BrowserLayout, by: std::time::Duration) {
        layout.last_input_at -= by;
        if let Some(at) = layout.pending_external_reload.as_mut() {
            *at -= by;
        }
    }

    /// Tick once to notice a write, then once more after the debounce windows.
    fn settle(layout: &mut BrowserLayout) {
        tick(layout);
        elapse(layout, events::EXTERNAL_WRITE_SETTLE + events::INPUT_IDLE);
        tick(layout);
    }

    /// A layout past its startup input-idle window, plus the Tokio runtime
    /// the reload's background health tasks spawn on.
    fn live_layout() -> (BrowserLayout, std::path::PathBuf, tokio::runtime::Runtime) {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let (mut layout, root) = repo_layout();
        elapse(&mut layout, events::INPUT_IDLE);
        tick(&mut layout);
        assert!(layout.pending_external_reload.is_none());
        (layout, root, rt)
    }

    #[test]
    fn external_write_reloads_the_collections_tab() {
        let (mut layout, root, rt) = live_layout();
        let _rt = rt.enter();
        external_insert(&root, "agent-col");
        assert!(listed_collection_ids(&mut layout).is_empty());

        tick(&mut layout);
        assert!(layout.pending_external_reload.is_some(), "noticed");
        assert!(listed_collection_ids(&mut layout).is_empty(), "but waits to settle");

        elapse(&mut layout, events::EXTERNAL_WRITE_SETTLE + events::INPUT_IDLE);
        tick(&mut layout);
        assert_eq!(listed_collection_ids(&mut layout), vec!["agent-col".to_string()]);
        assert!(layout.pending_external_reload.is_none(), "reloaded once, nothing pending");
    }

    #[test]
    fn a_write_before_the_first_poll_is_not_mistaken_for_the_baseline() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _rt = rt.enter();
        let (mut layout, root) = repo_layout();
        // Lands after the panels loaded but before any tick polled.
        external_insert(&root, "early");

        elapse(&mut layout, events::INPUT_IDLE);
        settle(&mut layout);

        assert_eq!(listed_collection_ids(&mut layout), vec!["early".to_string()]);
    }

    #[test]
    fn own_writes_do_not_trigger_a_reload() {
        let (mut layout, _root, rt) = live_layout();
        let _rt = rt.enter();
        layout.workspace.focus_db().insert_collection(&e2e_collection("mine", "mine")).unwrap();

        settle(&mut layout);

        assert!(layout.pending_external_reload.is_none());
        assert!(listed_collection_ids(&mut layout).is_empty());
    }

    #[test]
    fn an_own_write_is_not_blamed_on_a_later_bookkeeping_commit() {
        let (mut layout, root, rt) = live_layout();
        let _rt = rt.enter();
        // The TUI writes content itself (bumps content_version, not data_version)…
        layout.workspace.focus_db().insert_collection(&e2e_collection("mine", "mine")).unwrap();
        tick(&mut layout);
        // …then another process commits bookkeeping only.
        bookkeeping_commit(&root);
        tick(&mut layout);

        assert!(layout.pending_external_reload.is_none(), "own write blamed on the heartbeat");
    }

    #[test]
    fn a_saved_comment_is_not_blamed_on_the_inbox_worker() {
        use codemark_core::engine::bookmark::BookmarkComment;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut layout, root, rt) = live_layout();
        let _rt = rt.enter();
        {
            let db = layout.workspace.focus_db();
            db.insert_bookmark(&e2e_bookmark("bm", "fn a", "src/a.rs")).unwrap();
            let thread =
                BookmarkComment { id: "root".into(), ..BookmarkComment::new("bm", "ana", "hi") };
            db.insert_comments(&[thread]).unwrap();
        }
        tick(&mut layout); // baseline the setup writes
        layout.comment_draft = Some(comment_draft::CommentDraft::new(
            "bm".into(),
            None,
            comment_draft::DraftKind::Reply { root_id: "root".into() },
            text_area::TextArea::new("a reply"),
        ));
        // Ctrl+S writes the comment and hands off to the inbox worker…
        let save = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        layout.handle_event(&crate::event::Event::Key(save));
        assert!(layout.comment_draft.is_none(), "saved");
        // …which commits bookkeeping before the next tick.
        bookkeeping_commit(&root);
        tick(&mut layout);

        assert!(layout.pending_external_reload.is_none(), "own comment blamed on the inbox worker");
    }

    #[test]
    fn bookkeeping_writes_by_another_process_do_not_reload() {
        let (mut layout, root, rt) = live_layout();
        let _rt = rt.enter();
        // Like an agent-bridge heartbeat: a commit to a table no view shows.
        for _ in 0..3 {
            bookkeeping_commit(&root);
            tick(&mut layout);
            assert!(layout.pending_external_reload.is_none(), "heartbeat queued a reload");
        }
    }

    #[test]
    fn a_burst_of_writes_reloads_once_it_goes_quiet() {
        let (mut layout, root, rt) = live_layout();
        let _rt = rt.enter();
        // Keep writing inside the settle window: no reload yet.
        for i in 0..5 {
            external_insert(&root, &format!("burst-{i}"));
            tick(&mut layout);
            elapse(&mut layout, events::EXTERNAL_WRITE_SETTLE / 2);
            assert!(layout.pending_external_reload.is_some());
            assert!(listed_collection_ids(&mut layout).is_empty(), "rebuilt mid-burst");
        }

        elapse(&mut layout, events::EXTERNAL_WRITE_SETTLE + events::INPUT_IDLE);
        tick(&mut layout);

        assert_eq!(listed_collection_ids(&mut layout).len(), 5);
        assert!(layout.pending_external_reload.is_none());
    }

    #[test]
    fn reload_waits_while_the_user_is_typing_or_in_a_dialog() {
        let (mut layout, root, rt) = live_layout();
        let _rt = rt.enter();
        external_insert(&root, "later");
        tick(&mut layout);
        elapse(&mut layout, events::EXTERNAL_WRITE_SETTLE);

        // Recent input holds the reload back.
        layout.last_input_at = std::time::Instant::now();
        tick(&mut layout);
        assert!(layout.pending_external_reload.is_some());
        assert!(listed_collection_ids(&mut layout).is_empty());

        // So does the filter input, however long it stays open.
        layout.previous_focus = Some(FocusArea::ContentPanel);
        elapse(&mut layout, events::INPUT_IDLE);
        tick(&mut layout);
        assert!(listed_collection_ids(&mut layout).is_empty());
        layout.previous_focus = None;

        // And the search bar, even after a pause in typing.
        layout.set_focus(FocusArea::Search);
        elapse(&mut layout, events::INPUT_IDLE);
        tick(&mut layout);
        assert!(listed_collection_ids(&mut layout).is_empty());

        // Once the user is idle again, the pending reload runs.
        layout.set_focus(FocusArea::ContentPanel);
        tick(&mut layout);
        assert_eq!(listed_collection_ids(&mut layout), vec!["later".to_string()]);
    }

    #[test]
    fn a_reload_drops_results_computed_before_it() {
        let (mut layout, root, rt) = live_layout();
        let _rt = rt.enter();
        let (generation, request) = (layout.health_generation, layout.active_preview_request);
        external_insert(&root, "x");
        settle(&mut layout);
        assert_ne!(layout.health_generation, generation, "older health batches are dropped");
        assert_ne!(layout.active_preview_request, request, "an in-flight preview is dropped");
    }

    #[test]
    fn a_branch_checked_elsewhere_does_not_filter_bookmarks() {
        let (mut layout, _root, rt) = live_layout();
        let _rt = rt.enter();
        let branches = layout.left_pane.filters_panel.get_list_panel_mut(1).unwrap();
        branches.set_items(vec![PanelItem::new("main").user_data("main")]);
        branches.activate_by_user_data("main");

        let bookmarks = layout.tab_position(ContentTab::Bookmarks);
        layout.left_pane.content_panel.tabs.set_selected(bookmarks);
        assert!(!layout.has_active_tag_or_branch_filter(), "Bookmarks hide Branches");

        let collections = layout.tab_position(ContentTab::Collections);
        layout.left_pane.content_panel.tabs.set_selected(collections);
        assert!(layout.has_active_tag_or_branch_filter(), "Collections honor it");
    }

    #[test]
    fn a_reload_keeps_checked_tag_filters() {
        use codemark_core::engine::bookmark::CollectionTag;
        let (mut layout, root, rt) = live_layout();
        let _rt = rt.enter();
        let other = external_insert(&root, "tagged");
        other.insert_collection(&e2e_collection("untagged", "untagged")).unwrap();
        other
            .insert_collection_tag(&CollectionTag {
                collection_id: "tagged".into(),
                tag: "auth".into(),
                added_at: "2026-01-01T00:00:00Z".into(),
                added_by: None,
            })
            .unwrap();
        settle(&mut layout);
        assert_eq!(listed_collection_ids(&mut layout).len(), 2);

        // Check the `auth` tag filter, then let another process write.
        layout.left_pane.filters_panel.get_list_panel_mut(0).unwrap().activate_by_user_data("auth");
        layout.update_tours_collections();
        assert_eq!(listed_collection_ids(&mut layout), vec!["tagged".to_string()]);
        external_insert(&root, "another-untagged");
        settle(&mut layout);

        let tags = layout.left_pane.filters_panel.get_list_panel_mut(0).unwrap().active_items();
        assert_eq!(tags, vec!["auth".to_string()], "the checked tag survives the reload");
        assert_eq!(
            listed_collection_ids(&mut layout),
            vec!["tagged".to_string()],
            "and still narrows the list"
        );
    }

    // ---------------------------------------------------------------------
    // Agent bridge: the per-tick poll that keeps the open step's comments and
    // agent status live. Agents (and the TUI's own inbox worker) commit
    // heartbeats every few seconds, so the poll must tell those apart from
    // writes that change what the step shows.
    // ---------------------------------------------------------------------

    use crate::component::{AgentPending, ThreadAgent};
    use codemark_core::engine::agent::{AgentSession, Delivery};
    use codemark_core::engine::bookmark::BookmarkComment;

    /// `StartupTour` opened on its only step, with the step's preview
    /// settled and the agent-bridge poll baselined. The tick counter is
    /// reset so the test's ticks stay clear of the every-20-ticks inbox run
    /// (a background thread that would write to the database on its own).
    fn bridge_layout() -> (BrowserLayout, std::path::PathBuf) {
        let mut layout = startup_layout();
        let root = layout.db().path().parent().unwrap().parent().unwrap().to_path_buf();
        layout.open_collection("StartupTour").expect("collection opens");
        layout.tick_count = 0;
        for _ in 0..4 {
            tick(&mut layout);
        }
        assert_eq!(layout.right_pane.current_step_bookmark_id(), Some("bm-start"));
        (layout, root)
    }

    fn other_connection(root: &std::path::Path) -> Database {
        Database::open(&root.join(".codemark").join("codemark.db")).expect("open")
    }

    /// The agent shown on the open step's thread `root_id`, if any.
    fn shown_agent(layout: &BrowserLayout, root_id: &str) -> Option<ThreadAgent> {
        let preview = layout.right_pane.steps.get_step_preview().expect("step preview");
        let anchored = preview.threads().iter().find(|t| t.root_id == root_id).map(|t| &t.agent);
        let loose = preview.loose_threads().iter().find(|t| t.root_id == root_id).map(|t| &t.agent);
        anchored.or(loose).cloned().flatten()
    }

    /// Regression: every heartbeat another process committed (each running
    /// agent's, every 5 s) made the poll re-read the step's comments and
    /// re-render its three markdown templates on the UI thread, superseding
    /// any background render in flight — periodic stalls, and a collection
    /// opened during one waited behind it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn agent_heartbeats_do_not_rerender_the_open_step() {
        let (mut layout, root) = bridge_layout();
        let other = other_connection(&root);
        let session = AgentSession::new("claude-code", Some("claude".into()));
        other.insert_agent_session(&session).expect("session");
        tick(&mut layout);

        let request = layout.right_pane.step_preview_request();
        for _ in 0..3 {
            other.heartbeat_agent_session(&session.id).expect("heartbeat");
            tick(&mut layout);
            assert_eq!(
                layout.right_pane.step_preview_request(),
                request,
                "a heartbeat re-rendered the open step"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_comment_written_elsewhere_shows_on_the_open_step() {
        let (mut layout, root) = bridge_layout();
        let other = other_connection(&root);
        let comment = BookmarkComment {
            id: "from-agent".into(),
            ..BookmarkComment::new("bm-start", "claude", "looks fine")
        };
        other.insert_comment(&comment).expect("comment");
        tick(&mut layout);

        let step = layout.right_pane.current_step().expect("step");
        assert!(step.bookmark.comments.iter().any(|c| c.id == "from-agent"));
        let preview = layout.right_pane.steps.get_step_preview().expect("step preview");
        let drawn = preview.threads().iter().any(|t| t.root_id == "from-agent")
            || preview.loose_threads().iter().any(|t| t.root_id == "from-agent");
        assert!(drawn, "the new thread is drawn in the preview");

        // The Info tab lists comments too, re-rendered in the background:
        // apply the result.
        let comments_tab = |layout: &BrowserLayout| match layout
            .right_pane
            .steps
            .panels
            .get(super::right_pane::INFO_TAB_INDEX)
        {
            Some(TabContent::Markdown(md)) => md.markdown().to_string(),
            _ => panic!("info tab"),
        };
        assert!(!comments_tab(&layout).contains("looks fine"), "rendered off the UI thread");
        let ready = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let event = layout.event_handler.next().await.expect("event");
                if matches!(event, crate::event::Event::StepPreviewReady { .. }) {
                    break event;
                }
            }
        })
        .await
        .expect("background step render");
        layout.handle_event(&ready);
        assert!(comments_tab(&layout).contains("looks fine"), "{}", comments_tab(&layout));
    }

    /// An agent status that expired on screen is corrected by the next
    /// unrelated write, even though the status loaded before the write and
    /// the one loaded after it read the same at the current time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unrelated_write_corrects_a_stale_agent_status() {
        let (mut layout, root) = bridge_layout();
        let other = other_connection(&root);
        let session = AgentSession::new("claude-code", Some("claude".into()));
        other.insert_agent_session(&session).expect("session");
        let question = BookmarkComment {
            id: "question".into(),
            ..BookmarkComment::new("bm-start", "me", "why?")
        };
        other.insert_comment(&question).expect("comment");
        other.bind_agent_thread("question", &session.id).expect("bind");
        other.insert_delivery(&Delivery::new("question", "question", &session.id)).expect("queue");
        tick(&mut layout);
        assert!(matches!(
            shown_agent(&layout, "question").expect("agent").pending,
            Some(AgentPending::Sending { .. })
        ));

        // What the screen held from an earlier rebuild, since gone stale.
        let preview = layout.right_pane.steps.get_step_preview_mut().expect("preview");
        let mut loose = preview.loose_threads().to_vec();
        for t in &mut loose {
            if let Some(agent) = t.agent.as_mut() {
                agent.pending = Some(AgentPending::Overdue);
            }
        }
        preview.set_loose_threads(loose);

        let bystander = AgentSession::new("pi", None);
        other.insert_agent_session(&bystander).expect("unrelated write");
        tick(&mut layout);
        assert!(
            matches!(
                shown_agent(&layout, "question").expect("agent").pending,
                Some(AgentPending::Sending { .. })
            ),
            "stale status kept: {:?}",
            shown_agent(&layout, "question")
        );
    }

    /// Heartbeats must not re-render the step, but they still keep an
    /// agent-owned thread's status current: a session that went quiet reads
    /// "offline" and its next heartbeat brings it back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_brings_a_quiet_agent_back_online() {
        let (mut layout, root) = bridge_layout();
        let other = other_connection(&root);
        let mut session = AgentSession::new("claude-code", Some("claude".into()));
        session.heartbeat_at = "2020-01-01T00:00:00.000Z".into();
        other.insert_agent_session(&session).expect("session");
        let question = BookmarkComment {
            id: "question".into(),
            ..BookmarkComment::new("bm-start", "me", "why?")
        };
        other.insert_comment(&question).expect("comment");
        other.bind_agent_thread("question", &session.id).expect("bind");
        other.insert_delivery(&Delivery::new("question", "question", &session.id)).expect("queue");
        tick(&mut layout);
        let pending = |layout: &BrowserLayout| {
            shown_agent(layout, "question").expect("agent-owned thread").pending
        };
        assert_eq!(pending(&layout), Some(AgentPending::Offline));

        other.heartbeat_agent_session(&session.id).expect("heartbeat");
        tick(&mut layout);
        assert!(
            matches!(pending(&layout), Some(AgentPending::Sending { .. })),
            "still offline after a heartbeat: {:?}",
            pending(&layout)
        );
    }
}
