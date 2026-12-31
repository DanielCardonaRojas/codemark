use crate::browser::tabbed_panel::{bookmark_health, persisted_bookmark_health};
use crate::browser::{
    DetailsPaneSize, PreviewPayload, RightPaneSize, SectionConfig, StepData, StepLiveUpdate,
    TabbedPanel,
};
use crate::component::{Component, MarkdownPanel};
use crate::event::Event;
use codemark_core::engine::bookmark::{Bookmark, Resolution};
use codemark_core::engine::resolution as live_resolution;
use codemark_core::git::checkout::{Checkout, Worktrees};
use codemark_core::parser::languages::{Language as CodemarkLanguage, ParseCache};
use codemark_core::storage::db::Database;
use codemark_core::templates::{self, load_template};
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Style, Stylize},
    widgets::{Block, Widget},
};
use std::collections::HashMap;

/// Tab index for the Info tab in the steps panel.
/// The steps panel has tabs in order: Steps (0), Info (1), Query (2).
pub const INFO_TAB_INDEX: usize = 1;

/// Tab indices for the bottom details panel, which holds Details (0) and
/// Comments (1) tabs created by [`TabbedPanel::new_details_comments`]. Keeping
/// these named avoids coupling the markdown-update sites to positional literals.
const DETAILS_TAB_INDEX: usize = 0;
const COMMENTS_TAB_INDEX: usize = 1;

/// Borrowed markdown templates used to render a bookmark preview. Bundled so
/// the render path takes one grouped argument instead of three loose strings.
#[derive(Clone, Copy)]
pub(crate) struct PreviewTemplates<'a> {
    pub show: &'a str,
    pub details: &'a str,
    pub comments: &'a str,
}

/// Draw `hint` right-aligned on the bottom border of `area`, when it fits
/// between the corners.
fn render_border_hint(area: Rect, buf: &mut Buffer, hint: &str) {
    use unicode_width::UnicodeWidthStr;
    let width = hint.width() as u16;
    if area.height < 2 || width + 2 > area.width {
        return;
    }
    let style = Style::default().fg(crate::theme::palette().accent);
    buf.set_string(area.right() - 1 - width, area.bottom() - 1, hint, style);
}

/// Draw a thin vertical rule down `area` (one column wide), splitting the
/// code from the comment list beside it.
fn render_split_divider(area: Rect, buf: &mut Buffer) {
    let style = Style::default().fg(crate::theme::palette().dim);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            buf[(x, y)].set_symbol("│").set_style(style);
        }
    }
}

/// Focus areas within the right pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPaneFocus {
    #[default]
    Steps,
    Details,
    /// The comment list beside the code (side-by-side layout only).
    Comments,
}

/// Where a bookmark's code is now, from live resolution.
pub(crate) struct LiveLocation {
    /// Absolute path of the file.
    pub abs_path: String,
    /// 0-indexed first line of the bookmarked node.
    pub start_line: usize,
    /// 0-indexed last line of the bookmarked node.
    pub end_line: usize,
    /// Byte range of the bookmarked node.
    pub byte_range: (usize, usize),
    /// The file's contents.
    pub source: String,
    pub status: live_resolution::LiveUIStatus,
}

/// Below this many rows the unfocused details pane squashes to its title bar
/// so the preview keeps the height (lazygit's squashed panels).
const DETAILS_SQUASH_BELOW_ROWS: u16 = 30;

/// Rows the preview keeps in the stacked layout while the details pane is
/// expanded below it: its frame plus one line of code.
const STACKED_MIN_PREVIEW_ROWS: u16 = 3;

/// What [`RightPane::reload_step_comments_if_changed`] found.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReloadOutcome {
    /// The step's comments changed: its markdown needs a re-render.
    pub comments_changed: bool,
    /// Anything on screen changed (comments or an agent's status).
    pub redraw: bool,
}

/// Where the right pane's markdown panels were scrolled to (overview, the
/// Info and Query tabs, Details, Comments), for [`RightPane::restore_reading`].
#[derive(Debug, Default, Clone)]
pub struct ReadingPositions(Vec<MarkdownPanel>);

/// What the right pane showed, by the `active_*` fields a refresh reloads
/// it from (see [`RightPane::active_snapshot`]).
#[derive(Debug, Default, Clone)]
pub struct ActiveSnapshot {
    bookmark_id: Option<String>,
    tour_name: Option<String>,
    remote_tour_id: Option<String>,
    repo_root: Option<String>,
    overview_active: bool,
    collection_id: Option<String>,
    collection_source: Option<String>,
    pager_current: usize,
    /// Selected Steps/Info/Query and Details/Comments tabs.
    steps_tab: usize,
    details_tab: usize,
    /// Code or Details (the comment list beside the code comes back as the
    /// code: it is only there in some layouts).
    focused: RightPaneFocus,
    /// The code preview as it was (cursor, scroll, selection), with the
    /// fingerprints of what it showed: a refresh reloading the same code
    /// then keeps it instead of jumping back to the range.
    preview: Option<crate::component::CodePreview>,
    shown_preview: Option<u64>,
    shown_preview_base: Option<u64>,
    reading: ReadingPositions,
}

impl ActiveSnapshot {
    /// The markdown panels' positions, to put back once a refresh has
    /// reloaded what this snapshot names.
    pub fn reading(&self) -> ReadingPositions {
        self.reading.clone()
    }
}

pub struct RightPane {
    /// Steps tabbed panel (Steps/Info)
    pub steps: TabbedPanel,
    /// Fingerprint of what the code preview shows (bookmark, file, range,
    /// code). A refresh that re-shows the same thing, such as the panel
    /// rebuild on `FocusGained`, keeps the user's cursor, scroll, folds and
    /// selected comment instead of jumping back to the bookmark.
    shown_preview: Option<u64>,
    /// [`Self::shown_preview`] without the range: the bookmark, file and code
    /// shown. When only the range changes (a live resolution replacing a
    /// placeholder) and the user has since moved, the cursor is kept.
    shown_preview_base: Option<u64>,
    /// Last resolved inline threads and the key they were built for, so
    /// paging back to a step doesn't parse its file again.
    inline_threads_cache: Option<(u64, super::inline_threads::Threads)>,
    /// Whether the last frame drew the details pane beside the preview
    /// ([`RightPaneSize::SideComments`]), its Comments tab listing threads
    /// level with their code.
    side_comments: std::cell::Cell<bool>,
    /// Where the comment list was drawn beside the code last frame.
    last_rail_area: std::cell::Cell<Rect>,
    /// Whether the right pane has focus while the comment list is its
    /// focused part (the list has no panel of its own to hold it).
    comments_focus: bool,
    /// Collection overview panel shown live while browsing collections
    /// (before a collection is entered with Enter).
    pub overview: MarkdownPanel,
    /// When true, the overview panel replaces the steps panel in the main area.
    pub overview_active: bool,
    /// Bookmark creation mode: the code alone, in one "File" tab, with no
    /// Info/Query tabs and no Details pane.
    file_only: bool,
    /// Cached health of the collection whose overview is shown, so the border
    /// health label can reflect it while browsing a collection (before entering
    /// its steps). `None` when no collection overview is active.
    pub overview_health: Option<crate::component::HealthStatus>,
    /// ID of the collection whose overview is shown, so a heal/sync can refresh
    /// [`overview_health`](Self::overview_health) without reloading the overview.
    pub active_collection_id: Option<String>,
    /// `imported_from_url` of the collection whose overview is shown. A pull
    /// re-imports a collection under a fresh id; this finds the replacement
    /// (names aren't unique) when a refresh reloads the overview.
    pub active_collection_source: Option<String>,
    /// Details panel showing bookmark metadata and comments (now template-driven)
    pub details: TabbedPanel,
    /// Data for each step in the current tour
    pub steps_data: Vec<StepData>,
    /// Currently focused section
    pub focused: RightPaneFocus,
    /// Pager total pages
    pub pager_total: usize,
    /// Pager current page
    pub pager_current: usize,
    /// Last rendered area
    pub last_area: std::cell::Cell<Rect>,
    /// Last rendered details area (set during render for accurate mouse hit testing)
    last_details_area: std::cell::Cell<Rect>,
    /// Details height configuration
    pub info_config: SectionConfig,
    /// Active tour name (if a tour is loaded)
    pub active_tour_name: Option<String>,
    /// Active bookmark ID (if a single bookmark is loaded)
    pub active_bookmark_id: Option<String>,
    /// Active remote tour id (if a remote tour *overview* is shown). Remote tours
    /// aren't local collections, so they have no `active_tour_name`; tracking the
    /// id here lets `refresh_all_panels` re-render the overview after a refresh
    /// instead of falling back to the first local collection.
    pub active_remote_tour_id: Option<String>,
    /// Owning repo root of the active preview item (bookmark/collection/tour),
    /// derived from the database a preview was loaded from (equivalent to the
    /// selected `PanelItem::repo_root()`, since both are `<root>` from the db path).
    /// Lets the refresh-restore path in `refresh_all_panels` re-load the active
    /// item from the correct repo's database rather than blindly from the focused
    /// repo. `None` means the item belongs to (or is resolved via) the focused
    /// repo. Set by the `load_*` methods; cleared alongside the other `active_*`
    /// fields in [`clear_preview_state`].
    pub active_repo_root: Option<String>,
    /// Where the open collection's (or bookmark's) files are read from: the
    /// worktree its branch is checked out in, or the main checkout. Set by the
    /// `load_*` methods; [`Checkout::Main`] when nothing is open.
    pub active_checkout: Checkout,
    /// Agent state of the current step's agent-owned threads, by root id
    /// (see `codemark_core::engine::agent`). Reloaded with the comments.
    agent_states: std::collections::HashMap<String, codemark_core::engine::agent::ThreadAgentState>,
    /// Bookmark whose agent states are loaded, so a step change reloads them.
    agent_states_for: Option<String>,
    /// Cached show template content to avoid repeated disk reads
    cached_show_template: String,
    /// Cached details template content to avoid repeated disk reads
    cached_details_template: String,
    /// Cached comments template content to avoid repeated disk reads
    cached_comments_template: String,
    /// Cached collection overview template content to avoid repeated disk reads
    cached_collection_overview_template: String,
    /// Flag set when step navigation changes and the caller must call update_preview
    pub needs_preview_update: bool,
    /// Cached HEAD commit hash to avoid re-running git I/O on every preview navigation
    cached_head_commit: Option<String>,
    /// Whether a bookmark preview is currently being resolved on a background
    /// task. While true the Content area shows a loading indicator instead of
    /// (possibly stale) code.
    loading: bool,
    /// Optional label (file path) shown next to the loading indicator.
    loading_label: Option<String>,
    /// Animation frame counter for the loading spinner.
    loading_tick: usize,
    /// Monotonic id of the step-preview render whose markdown should currently
    /// be applied. Bumped on every synchronous step render ([`update_preview`])
    /// and every spawned background render; a background result is applied only
    /// if it still carries this id. Guards against an *older* render of the same
    /// bookmark clobbering a newer one — e.g. an in-flight task completing after
    /// a `FocusGained` reload re-rendered the step, or after rapid A→B→A paging.
    step_preview_request: u64,
    /// Monotonic id of the currently open collection load. Bumped every time a
    /// collection/tour is (re)loaded via [`load_tour_live`]; the background live
    /// step-resolution batch carries the generation it was spawned for, so a
    /// batch from a previously-open collection is dropped on arrival.
    collection_generation: u64,
}

/// Render a bookmark to markdown using the given handlebars template content.
///
/// Shared by [`RightPane::generate_markdown`] and the background preview builder
/// so the two never diverge. Pure computation (no `&self`), safe to call off the
/// UI thread.
fn render_bookmark_markdown(
    db: &Database,
    bm: &Bookmark,
    resolutions: &[Resolution],
    template_content: &str,
    current_head: Option<&str>,
) -> String {
    let repo_path = db.path().parent().unwrap_or_else(|| db.path());
    let collections = collection_names_for(db, &bm.id);
    render_bookmark_markdown_at(
        repo_path,
        bm,
        resolutions,
        &collections,
        template_content,
        current_head,
    )
}

/// Names of the collections a bookmark belongs to, for the Details pane.
/// A lookup failure degrades to "none" (logged) rather than breaking the render.
pub(crate) fn collection_names_for(db: &Database, bookmark_id: &str) -> Vec<String> {
    match db.list_collections_for_bookmark(bookmark_id) {
        Ok(collections) => collections.into_iter().map(|c| c.name).collect(),
        Err(e) => {
            tracing::warn!(target: "codemark::db", bookmark_id, error = %e, "failed to list collections for bookmark");
            Vec::new()
        }
    }
}

/// Render a bookmark to markdown given the repository path directly (rather than
/// a [`Database`]). The database is only ever consulted for `db.path()` here, so
/// taking the path lets this run on a background task with no DB handle — see
/// [`BrowserLayout::spawn_step_markdown_task`](crate::browser::BrowserLayout).
pub(crate) fn render_bookmark_markdown_at(
    repo_path: &std::path::Path,
    bm: &Bookmark,
    resolutions: &[Resolution],
    collections: &[String],
    template_content: &str,
    current_head: Option<&str>,
) -> String {
    let context =
        templates::BookmarkTemplateContext::from_bookmark(bm, resolutions, repo_path, current_head)
            .with_collections(collections.to_vec());
    let handlebars = templates::create_handlebars_engine();

    match handlebars.render_template(template_content, &context) {
        Ok(rendered) => rendered,
        Err(e) => {
            // Fallback to simple format if template fails
            format!(
                "# Bookmark: {}\n\nError rendering template: {}",
                &bm.id[..8.min(bm.id.len())],
                e
            )
        }
    }
}

/// Which step [`RightPane::load_collection_live_at`] opens a collection on.
#[derive(Debug, Clone, Copy)]
pub enum StepTarget<'a> {
    /// The step at this position (clamped to the last step).
    Index(usize),
    /// The step holding the bookmark with this full id.
    Bookmark(&'a str),
}

impl RightPane {
    /// Create a new right pane.
    pub fn new(db: &Database) -> Self {
        let cached_show_template = load_template(templates::SHOW_TEMPLATE);
        let cached_details_template = load_template(templates::DETAILS_TEMPLATE);
        let cached_comments_template = load_template(templates::COMMENTS_TEMPLATE);
        let cached_collection_overview_template =
            load_template(templates::COLLECTION_OVERVIEW_TEMPLATE);

        let mut pane = Self {
            steps: TabbedPanel::new_steps_info(db),
            overview: MarkdownPanel::new(),
            overview_active: false,
            file_only: false,
            overview_health: None,
            active_collection_id: None,
            active_collection_source: None,
            details: TabbedPanel::new_details_comments(),
            steps_data: Vec::new(),
            focused: RightPaneFocus::Steps,
            pager_total: 0,
            pager_current: 0,
            last_area: std::cell::Cell::new(Rect::default()),
            last_details_area: std::cell::Cell::new(Rect::default()),
            info_config: SectionConfig::new(7, 13),
            active_tour_name: None,
            active_bookmark_id: None,
            active_remote_tour_id: None,
            active_repo_root: None,
            active_checkout: Checkout::Main,
            agent_states: Default::default(),
            agent_states_for: None,
            shown_preview: None,
            shown_preview_base: None,
            inline_threads_cache: None,
            side_comments: std::cell::Cell::new(false),
            last_rail_area: std::cell::Cell::new(Rect::default()),
            comments_focus: false,
            needs_preview_update: false,
            cached_show_template,
            cached_details_template,
            cached_comments_template,
            cached_collection_overview_template,
            cached_head_commit: {
                let db_dir = db.path().parent().unwrap_or_else(|| db.path());
                codemark_core::git::context::detect_context(db_dir).and_then(|ctx| ctx.head_commit)
            },
            loading: false,
            loading_label: None,
            loading_tick: 0,
            step_preview_request: 0,
            collection_generation: 0,
        };

        // Try to load the first tour automatically
        if let Ok(collections) = db.list_collections()
            && let Some((first_tour, _)) = collections.first()
        {
            let name = first_tour.name.clone();
            pane.load_tour(db, &name);
        }

        pane
    }

    /// Refresh the cached HEAD commit (call after switching databases or repos).
    pub fn refresh_head_commit(&mut self, db: &Database) {
        let db_dir = db.path().parent().unwrap_or_else(|| db.path());
        self.cached_head_commit =
            codemark_core::git::context::detect_context(db_dir).and_then(|ctx| ctx.head_commit);
    }

    /// The cached HEAD commit hash, if any (used by background preview tasks).
    pub fn head_commit(&self) -> Option<&str> {
        self.cached_head_commit.as_deref()
    }

    /// Recompute the cached health of every open collection step.
    ///
    /// `StepData.health` is captured when the collection loads, so without this
    /// the pager dots would drift from the bookmarks panel once the underlying
    /// state moves. This is the single refresh path, driven from both step
    /// navigation and live-health updates, so every staleness vector is covered:
    ///
    /// * **HEAD change** — [`refresh_head_commit`](Self::refresh_head_commit) is
    ///   called first, so a branch switch while the collection stays open (then
    ///   paging or a live-health batch) projects against the current checkout
    ///   rather than a stale cached commit.
    /// * **Bookmark change** — each bookmark is re-fetched from the database, so a
    ///   heal or sync that updates `current_resolution_id` or persisted health is
    ///   reflected instead of the load-time clone.
    ///
    /// Uses [`bookmark_health`] — the same HEAD-aware projection that seeds the
    /// value — so the pager keeps the full status nuance and matches the panel.
    /// Cheap enough for the small step count of a collection; the early return
    /// keeps it off the path where no collection is open.
    pub fn refresh_step_health(&mut self, db: &Database) {
        if self.steps_data.is_empty() {
            return;
        }
        self.refresh_head_commit(db);
        let head = self.cached_head_commit.clone();
        for step in self.steps_data.iter_mut() {
            let fresh = db.get_bookmark(&step.bookmark.id).ok().flatten();
            let bookmark = fresh.as_ref().unwrap_or(&step.bookmark);
            // A heal or sync can't make a file appear in this checkout; keep
            // the reason the step can't be shown instead of a persisted dot.
            if step.health == crate::component::HealthStatus::NotCheckedOut {
                continue;
            }
            step.health = bookmark_health(bookmark, db, head.as_deref());
        }
    }

    /// Refresh [`overview_health`](Self::overview_health) from the database.
    /// Called after a heal or sync that may have changed the collection's health
    /// while its overview is on screen (where `steps_data` is empty so
    /// [`refresh_step_health`](Self::refresh_step_health) is a no-op).
    pub fn refresh_overview_health(&mut self, db: &Database) {
        let Some(id) = self.active_collection_id.clone() else { return };

        // A pull re-imports an existing collection under a *fresh* id and
        // deletes the old row, so the id captured when the overview was opened
        // can be dangling by the time the sync completes. Re-anchor onto the
        // replacement by name — the import carries the name over — otherwise
        // the lookup below misses and the pre-pull label stays on screen.
        let id = match db.get_collection_by_id(&id) {
            Ok(Some(_)) => id,
            _ => {
                let Some(name) = self.active_tour_name.clone() else { return };
                let Some(replacement) = db.get_collection_by_name(&name).ok().flatten() else {
                    return;
                };
                self.active_collection_id = Some(replacement.id.clone());
                replacement.id
            }
        };

        // Recompute from bookmark resolutions so the label reflects the current
        // state, not a stale persisted value — sync/pull can change the
        // underlying bookmarks without updating collection.health.
        let _ = db.recompute_collection_health(&id);
        let Some(collection) = db.get_collection_by_id(&id).ok().flatten() else { return };
        self.overview_health = collection.health.map(|h| match h {
            codemark_core::engine::bookmark::CollectionHealth::Active => {
                crate::component::HealthStatus::Healthy
            }
            codemark_core::engine::bookmark::CollectionHealth::Drifted => {
                crate::component::HealthStatus::Drifted
            }
            codemark_core::engine::bookmark::CollectionHealth::Stale => {
                crate::component::HealthStatus::Broken
            }
        });
    }

    /// Whether a bookmark preview is currently being resolved.
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Enter the loading state for an in-flight preview, optionally labeled with
    /// the file path so the user sees *what* is loading.
    pub fn begin_loading(&mut self, label: Option<String>) {
        self.loading = true;
        self.loading_label = label;
    }

    /// Enter the loading state for a single-bookmark preview, replacing any active
    /// collection/tour overview.
    ///
    /// A bare [`begin_loading`](Self::begin_loading) keeps `overview_active` set,
    /// so the render path (which shows the overview *instead of* the loading
    /// block while it's active) would leave the previous tab's overview on screen.
    /// Clearing it here makes the loading indicator show immediately when a tab
    /// switch hands a bookmark resolve to the background.
    pub fn begin_bookmark_loading(&mut self, label: Option<String>) {
        self.overview_active = false;
        self.begin_loading(label);
    }

    /// Leave the loading state without applying a preview (e.g. on failure).
    pub fn finish_loading(&mut self) {
        self.loading = false;
        self.loading_label = None;
    }

    /// Advance the loading spinner animation by one frame.
    pub fn advance_loading_spinner(&mut self) {
        self.loading_tick = self.loading_tick.wrapping_add(1);
    }

    /// Re-apply the active syntax theme to the code preview panes, re-highlighting
    /// their current content. Called after a runtime theme change so existing
    /// previews don't keep their old colors.
    pub fn reapply_theme(&mut self) {
        self.steps.reapply_preview_theme();
    }

    /// Fully re-render the preview for the current step: the code pane *and* the
    /// Info/Details/Comments markdown, synchronously.
    ///
    /// Used by the load paths (entering a collection/tour, single-bookmark
    /// preview), where one synchronous render is fine. The per-keypress paging
    /// path does **not** use this — it splits into [`update_step_code`] (cheap,
    /// inline) plus a background markdown render (see
    /// [`BrowserLayout::spawn_step_markdown_task`](crate::browser::BrowserLayout))
    /// so paging never blocks on the expensive markdown.
    ///
    /// This deliberately does **not** call [`refresh_step_health`], which spawns
    /// a `git rev-parse` subprocess and runs per-step git ancestry queries; step
    /// health is kept current by `LiveHealthBatch`/`HealComplete`/`SyncComplete`
    /// and refreshed on `FocusGained` (the only time HEAD moves while a
    /// collection stays open).
    pub fn update_preview(&mut self, db: &Database) {
        // Rendering synchronously here supersedes any in-flight background step
        // render, so bump the request id: a task spawned before this call now
        // carries a stale id and its result is dropped rather than overwriting
        // the fresh markdown we're about to apply.
        self.next_step_preview_request();
        self.update_step_code();
        self.update_step_markdown(db);
    }

    /// Bump and return the step-preview request id. Taken by every synchronous
    /// step render and every spawned background render; a background result is
    /// applied only if it still matches [`step_preview_request`], so an older
    /// render can never clobber a newer one for the same bookmark.
    pub fn next_step_preview_request(&mut self) -> u64 {
        self.step_preview_request = self.step_preview_request.wrapping_add(1);
        self.step_preview_request
    }

    /// The id of the step-preview render whose result should currently be applied.
    pub fn step_preview_request(&self) -> u64 {
        self.step_preview_request
    }

    /// The generation of the current `steps_data`. A background live
    /// step-resolution batch is applied only if it still matches this, so a
    /// batch spawned for content the user has since navigated away from is
    /// dropped.
    pub fn collection_generation(&self) -> u64 {
        self.collection_generation
    }

    /// Invalidate any in-flight background collection step-resolution batch.
    ///
    /// The generation identifies the current contents of `steps_data`; bumping it
    /// makes [`apply_step_live_updates`](Self::apply_step_live_updates) drop a
    /// batch spawned for a previous load. Every path that replaces or clears
    /// `steps_data` (loading a single bookmark, an overview, another collection,
    /// or clearing the preview) must call this, or a stale batch could clobber
    /// the unrelated content that replaced the steps — e.g. its index-zero update
    /// overwriting a freshly selected single bookmark's path/range/health.
    fn invalidate_pending_step_resolution(&mut self) {
        self.collection_generation = self.collection_generation.wrapping_add(1);
    }

    /// Update only the code pane (and the cheap Query tab) for the current step.
    ///
    /// This is the visible part the user watches while paging, and it is cheap —
    /// a file read plus a syntax highlight that is cached per step (see
    /// [`CodePreview::set_code_keyed`](crate::component::CodePreview::set_code_keyed))
    /// — so it runs inline on every pager move for instant feedback. The
    /// expensive Info/Details/Comments markdown is rendered off-thread instead.
    pub fn update_step_code(&mut self) {
        let Some(step) = self.steps_data.get(self.pager_current) else { return };

        let code = match (step.health, self.active_checkout.branch()) {
            // Say why there is nothing to show rather than "could not load".
            (crate::component::HealthStatus::NotCheckedOut, Some(branch)) => {
                not_checked_out_message(&step.bookmark.file_path, branch)
            }
            _ => std::fs::read_to_string(&step.file_path)
                .unwrap_or_else(|_| format!("Error: Could not load file {}", step.file_path)),
        };
        let ext = std::path::Path::new(&step.file_path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("txt")
            .to_string();
        // Use the bookmark's relative file path (or the resolution's override).
        let relative_path = step
            .resolution
            .as_ref()
            .and_then(|r| r.file_path.clone())
            .unwrap_or_else(|| step.bookmark.file_path.clone());
        let resolved = step.resolved;
        let line_number = step.line_number;
        let line_end = step.line_end;
        let query = step.bookmark.query.clone();
        let bookmark_id = step.bookmark.id.clone();
        let range = resolved.then_some((line_number, line_end));
        self.show_step_code(&bookmark_id, code, ext, relative_path, range);

        // The Query tab is just the raw query text (no rendering), so set it here.
        if let Some(query_preview) = self.steps.get_query_preview_mut() {
            query_preview.set_code(query);
            query_preview.set_extension(crate::component::highlight::QUERY_EXTENSION.to_string());
        }
        self.refresh_inline_comments();
    }

    /// Put a step's code in the preview and place the cursor on its range,
    /// unless the preview already shows exactly this (same bookmark, file,
    /// range and code): then it is a refresh, and the user's cursor, scroll,
    /// folds and selected comment stay as they are.
    fn show_step_code(
        &mut self,
        bookmark_id: &str,
        code: String,
        ext: String,
        header: String,
        range: Option<(usize, Option<usize>)>,
    ) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (bookmark_id, &code, &ext, &header).hash(&mut hasher);
        let base = hasher.finish();
        range.hash(&mut hasher);
        let fingerprint = hasher.finish();
        tracing::debug!(
            target: "codemark::ui",
            bookmark = %bookmark_id,
            ?range,
            code_len = code.len(),
            same = self.shown_preview == Some(fingerprint),
            "showing step code"
        );
        if self.shown_preview == Some(fingerprint) {
            tracing::debug!(target: "codemark::ui", bookmark = %bookmark_id, "preview unchanged; keeping cursor");
            return;
        }
        let Some(preview) = self.steps.get_step_preview_mut() else { return };
        // Same code, new range, and the user has moved since it was shown:
        // a range arriving late (the live resolution after a placeholder)
        // updates the highlight but must not yank the cursor or the scroll.
        if self.shown_preview_base == Some(base) && preview.user_moved() {
            tracing::debug!(target: "codemark::ui", bookmark = %bookmark_id, "range updated; keeping the user's cursor");
            match range {
                Some((line, end)) => preview.set_range_highlight(line, end),
                None => preview.set_range_highlight(0, None),
            }
            self.shown_preview = Some(fingerprint);
            return;
        }
        // Keyed set reuses a cached highlight when this step was visited
        // before, and sets code+extension together to avoid a double
        // highlight when the language changes between steps.
        preview.set_code_keyed(code, ext);
        tracing::debug!(target: "codemark::ui", relative_path = %header, "Setting preview file header");
        preview.set_file_header(Some(header));
        match range {
            Some((line, end)) => preview.jump_to_range(line, end),
            // Query no longer resolves: show the file without a stale range
            // highlight/gutter.
            None => preview.clear_selection(),
        }
        self.shown_preview = Some(fingerprint);
        self.shown_preview_base = Some(base);
    }

    /// Resolve the current step's anchored comments against the code in the
    /// preview and show them inline under the code they point at.
    ///
    /// Runs whenever the preview's code or range changes (step change, live
    /// re-resolution, a new comment): anchors are re-resolved live, never
    /// stored, so they follow the code as it is now.
    pub fn refresh_inline_comments(&mut self) {
        let Some(step) = self.steps_data.get(self.pager_current) else { return };
        let lines =
            step.resolved.then(|| (step.line_number, step.line_end.unwrap_or(step.line_number)));
        let (byte_range, byte_range_source) = (step.byte_range, step.byte_range_source);
        let bookmark = step.bookmark.clone();
        let cache = &mut self.inline_threads_cache;
        let agents = if self.agent_states_for.as_deref() == Some(bookmark.id.as_str()) {
            &self.agent_states
        } else {
            &Default::default()
        };
        if let Some(preview) = self.steps.get_step_preview_mut() {
            let code = preview.code();
            let byte_range =
                super::inline_threads::trusted_range(code, byte_range, byte_range_source);
            // Resolving parses the whole file; reuse the last result while
            // the code, range and comments are unchanged (paging, refreshes).
            let key = super::inline_threads::cache_key(&bookmark, code, lines, byte_range);
            let threads = match cache {
                Some((cached_key, threads)) if *cached_key == key => threads.clone(),
                _ => {
                    let threads = super::inline_threads::build_inline_threads(
                        &bookmark, code, lines, byte_range,
                    );
                    *cache = Some((key, threads.clone()));
                    threads
                }
            };
            let mut threads = threads;
            let agent_of =
                |root_id: &str| agents.get(root_id).map(super::inline_threads::thread_agent);
            for t in &mut threads.anchored {
                t.agent = agent_of(&t.root_id);
            }
            for t in &mut threads.loose {
                t.agent = agent_of(&t.root_id);
            }
            tracing::debug!(
                target: "codemark::comments",
                bookmark = %bookmark.id,
                anchored = threads.anchored.len(),
                loose = threads.loose.len(),
                "inline comments refreshed"
            );
            preview.set_threads(threads.anchored);
            preview.set_loose_threads(threads.loose);
        }
    }

    /// Reload the current step's comments from `db` after one was added, then
    /// refresh the inline threads and the Comments tab.
    pub fn reload_step_comments(&mut self, db: &Database) {
        let Some(step) = self.steps_data.get_mut(self.pager_current) else { return };
        match db.list_comments_for_bookmark(&step.bookmark.id) {
            Ok(comments) => step.bookmark.comments = comments,
            Err(e) => {
                tracing::warn!(target: "codemark::comments", error = %e, "failed to reload comments");
                return;
            }
        }
        self.reload_agent_states(db);
        self.refresh_inline_comments();
        // Supersede any background render of this step started before the
        // save, or its stale Comments tab would replace the fresh one.
        self.next_step_preview_request();
        self.update_step_markdown(db);
    }

    /// The agent-bridge poll's reload, for when another process committed:
    /// re-read the step's comments and agent state, and rebuild the inline
    /// threads only if what they show changed. Returns whether the comments
    /// changed, so the caller re-renders the step's markdown — in the
    /// background — only then.
    ///
    /// Cheap by design: agents commit a heartbeat every few seconds, and a
    /// heartbeat must not cost a template render on the UI thread.
    pub fn reload_step_comments_if_changed(&mut self, db: &Database) -> ReloadOutcome {
        let Some(step) = self.steps_data.get_mut(self.pager_current) else {
            return ReloadOutcome::default();
        };
        let comments = match db.list_comments_for_bookmark(&step.bookmark.id) {
            Ok(comments) => comments,
            Err(e) => {
                tracing::warn!(target: "codemark::comments", error = %e, "failed to reload comments");
                return ReloadOutcome::default();
            }
        };
        let comments_changed = comments != step.bookmark.comments;
        if comments_changed {
            step.bookmark.comments = comments;
        }
        self.reload_agent_states(db);
        // Against what the threads show, not the states loaded before: a
        // status that expired since (offline, overdue) reads the same from
        // both at the current time, and the screen would keep the old one.
        let agents_changed = self.shown_agents() != self.displayed_agents();
        if comments_changed || agents_changed {
            self.refresh_inline_comments();
        }
        tracing::debug!(target: "codemark::agent", comments_changed, agents_changed, "agent bridge reload");
        ReloadOutcome { comments_changed, redraw: comments_changed || agents_changed }
    }

    /// What the current step's agent-owned threads show, by root id. Agent
    /// state carries bookkeeping (heartbeat times) that changes on every
    /// heartbeat; this is the part that reaches the screen.
    fn shown_agents(&self) -> Vec<(String, crate::component::ThreadAgent)> {
        if !self.agent_states_current() {
            return Vec::new();
        }
        let mut shown: Vec<_> = self
            .agent_states
            .iter()
            .map(|(root, state)| (root.clone(), super::inline_threads::thread_agent(state)))
            .collect();
        shown.sort_by(|a, b| a.0.cmp(&b.0));
        shown
    }

    /// What the step preview's threads show for their agents now, by root
    /// id, in the order of [`Self::shown_agents`].
    fn displayed_agents(&self) -> Vec<(String, crate::component::ThreadAgent)> {
        let Some(preview) = self.steps.get_step_preview() else { return Vec::new() };
        let anchored = preview.threads().iter().map(|t| (&t.root_id, &t.agent));
        let loose = preview.loose_threads().iter().map(|t| (&t.root_id, &t.agent));
        let mut shown: Vec<_> = anchored
            .chain(loose)
            .filter_map(|(root, agent)| agent.clone().map(|a| (root.clone(), a)))
            .collect();
        shown.sort_by(|a, b| a.0.cmp(&b.0));
        shown
    }

    /// Whether any thread on the current step is owned by an agent.
    pub fn has_agent_threads(&self) -> bool {
        self.agent_states_current() && !self.agent_states.is_empty()
    }

    /// Load the agent state of the current step's threads from `db`.
    /// Returns whether any thread is agent-owned.
    pub fn reload_agent_states(&mut self, db: &Database) -> bool {
        let Some(step) = self.steps_data.get(self.pager_current) else {
            self.agent_states.clear();
            self.agent_states_for = None;
            return false;
        };
        let roots: Vec<&str> = step
            .bookmark
            .comments
            .iter()
            .filter(|c| c.parent_id.is_none())
            .map(|c| c.id.as_str())
            .collect();
        match db.agent_thread_states(&roots) {
            Ok(states) => {
                self.agent_states = states;
                self.agent_states_for = Some(step.bookmark.id.clone());
                !self.agent_states.is_empty()
            }
            Err(e) => {
                tracing::warn!(target: "codemark::agent", error = %e, "failed to load agent thread states");
                // Don't retry every tick.
                self.agent_states_for = Some(step.bookmark.id.clone());
                false
            }
        }
    }

    /// Whether agent states are loaded for the step on screen.
    pub fn agent_states_current(&self) -> bool {
        self.agent_states_for.is_some()
            && self.agent_states_for.as_deref() == self.current_step_bookmark_id()
    }

    /// The bookmark shown in the code preview, with where its code is now.
    pub fn current_step(&self) -> Option<&crate::browser::StepData> {
        self.steps_data.get(self.pager_current)
    }

    /// Render and apply the Info/Details/Comments markdown for the current step
    /// synchronously. Split out of [`update_preview`] so the paging path can run
    /// the same work off-thread; the load paths call it inline via
    /// [`update_preview`].
    fn update_step_markdown(&mut self, db: &Database) {
        let Some(step) = self.steps_data.get(self.pager_current) else { return };
        let head_ref = self.cached_head_commit.as_deref();

        let info_markdown = self.generate_markdown(
            db,
            &step.bookmark,
            &step.resolutions,
            templates::SHOW_TEMPLATE,
            head_ref,
        );
        let details_markdown = self.generate_markdown(
            db,
            &step.bookmark,
            &step.resolutions,
            templates::DETAILS_TEMPLATE,
            head_ref,
        );
        let comments_markdown = self.generate_markdown(
            db,
            &step.bookmark,
            &step.resolutions,
            templates::COMMENTS_TEMPLATE,
            head_ref,
        );
        self.apply_step_markdown(crate::browser::StepPreviewMarkdown {
            info_markdown,
            details_markdown,
            comments_markdown,
        });
    }

    /// Apply pre-rendered step markdown to the Info tab and the bottom
    /// Details/Comments panes. Pure UI-thread assignment (no rendering), so it
    /// never blocks — this is the apply half of the background markdown render.
    pub fn apply_step_markdown(&mut self, markdown: crate::browser::StepPreviewMarkdown) {
        let crate::browser::StepPreviewMarkdown {
            info_markdown,
            details_markdown,
            comments_markdown,
        } = markdown;
        if let Some(md_panel) = self.steps.get_markdown_mut() {
            md_panel.set_markdown(info_markdown);
        }
        self.set_details_and_comments(details_markdown, comments_markdown);
    }

    /// The bookmark id of the step currently shown, if a collection/tour step is
    /// loaded. Used to drop a background step-markdown result once the user has
    /// paged on to a different step.
    pub fn current_step_bookmark_id(&self) -> Option<&str> {
        self.steps_data.get(self.pager_current).map(|s| s.bookmark.id.as_str())
    }

    /// The language of the bookmark currently shown, when it shows "No grammar"
    /// — i.e. the grammar the user would need to install to see it. `None` on a
    /// collection overview or for a bookmark whose grammar is present.
    pub fn missing_grammar_language(&self) -> Option<&str> {
        if self.overview_active {
            return None;
        }
        let step = self.steps_data.get(self.pager_current)?;
        (step.health == crate::component::HealthStatus::GrammarMissing)
            .then_some(step.bookmark.language.as_str())
    }

    /// The health to show on the preview-pane border. While browsing a collection
    /// overview this is the collection's cached health; otherwise it's the
    /// current step's health. `None` when nothing is loaded.
    pub fn preview_health(&self) -> Option<crate::component::HealthStatus> {
        if self.overview_active {
            self.overview_health
        } else {
            self.steps_data.get(self.pager_current).map(|s| s.health)
        }
    }

    /// Snapshot the current step's bookmark and resolutions for an off-thread
    /// markdown render. Returns `None` when no step is loaded.
    pub fn current_step_render_input(&self) -> Option<(Bookmark, Vec<Resolution>)> {
        self.steps_data.get(self.pager_current).map(|s| (s.bookmark.clone(), s.resolutions.clone()))
    }

    /// The cached Info/Details/Comments template strings, cloned so a background
    /// task can render markdown without touching the (non-`Send`) `RightPane`.
    pub fn markdown_templates(&self) -> (String, String, String) {
        (
            self.cached_show_template.clone(),
            self.cached_details_template.clone(),
            self.cached_comments_template.clone(),
        )
    }

    // @lat: [[tui-line-range-selection#Load bookmark with range]]
    /// Load a single bookmark for previewing from persisted data. `health` is
    /// supplied by the caller (the live-resolution fallback path) because the
    /// reason the live path failed — query unresolved vs. operational error —
    /// determines whether the label should say Unmatched or Error.
    pub fn load_bookmark(
        &mut self,
        db: &Database,
        bookmark_id: &str,
        health: crate::component::HealthStatus,
    ) {
        if let Ok(Some(bm)) = db.get_bookmark(bookmark_id) {
            let mut line_number = 0;
            let mut line_end = None;
            let mut file_path = bm.file_path.clone();

            // Get the best resolution for preview (from nearest ancestor commit)
            let resolution = db.get_preview_resolution(&bm.id).ok().flatten();

            // Get all resolutions for showing full history
            let resolutions = db.list_resolutions(&bm.id, 100).unwrap_or_default();

            // Extract line_range and file_path from the resolution
            if let Some(ref res) = resolution {
                if let Some(fp) = res.file_path.as_ref() {
                    file_path = fp.clone();
                }
                if let Some(lr) = res.line_range.as_ref() {
                    let parts: Vec<&str> = lr.split('-').collect();
                    if let (Some(start), Some(end)) = (
                        parts.first().and_then(|s| s.parse::<usize>().ok()),
                        parts.get(1).and_then(|s| s.parse::<usize>().ok()),
                    ) {
                        line_number = start.saturating_sub(1);
                        line_end = Some(end.saturating_sub(1));
                    } else if let Some(start) = parts.first().and_then(|s| s.parse::<usize>().ok())
                    {
                        line_number = start.saturating_sub(1);
                    }
                }
            }

            if let Ok(abs_path) = self.active_checkout.path_of(&file_path, db.path()) {
                self.steps_data = vec![StepData {
                    file_path: abs_path.to_string_lossy().to_string(),
                    line_number,
                    line_end,
                    bookmark: bm,
                    resolution,
                    resolutions,
                    health,
                    // Persisted fallback: the query didn't resolve live, so the
                    // range is stale and must not be highlighted.
                    resolved: false,
                    byte_range: None,
                    byte_range_source: None,
                }];
                self.pager_total = 1;
                self.pager_current = 0;
                self.active_bookmark_id = Some(bookmark_id.to_string());
                self.active_tour_name = None;
                self.active_remote_tour_id = None;
                self.active_repo_root = Self::repo_root_of(db);
                self.overview_active = false;
                self.overview_health = None;
                self.active_collection_id = None;
                // A single bookmark now owns the steps; drop any in-flight
                // collection resolve so its batch can't clobber this step.
                self.invalidate_pending_step_resolution();
                self.update_preview(db);
            }
        } else {
            // Bookmark not found - clear stale preview state
            self.clear_preview_state(db);
        }
    }

    /// Load a single bookmark for previewing using live (on-the-fly) resolution.
    ///
    /// Runs `resolve_transient()` synchronously via `block_on` to get the current
    /// location of the bookmarked code directly from disk + tree-sitter, without
    /// reading persisted resolutions from the database. Falls back to the
    /// persisted path (`load_bookmark()`) on error.
    pub fn load_bookmark_live(
        &mut self,
        db: &Database,
        bookmark_id: &str,
        session_cache: &mut HashMap<CodemarkLanguage, ParseCache>,
    ) {
        self.active_checkout = self.checkout_for_bookmark(db, bookmark_id);
        match Self::build_bookmark_preview(
            db,
            bookmark_id,
            session_cache,
            PreviewTemplates {
                show: &self.cached_show_template,
                details: &self.cached_details_template,
                comments: &self.cached_comments_template,
            },
            self.cached_head_commit.as_deref(),
            // Synchronous path runs on the UI runtime worker thread.
            true,
            &self.active_checkout,
        ) {
            Ok(Some(payload)) => {
                self.apply_preview(*payload);
                // apply_preview has no db; record the owning repo here so the
                // refresh-restore path reloads from the right repo.
                self.active_repo_root = Self::repo_root_of(db);
            }
            Ok(None) => self.clear_preview_state(db),
            Err(e) => {
                // Distinguish a missing grammar (No grammar) from
                // query-not-resolving (Unmatched) and operational failures
                // (Error) so the border label reflects the real cause.
                let health = crate::component::HealthStatus::from_resolution_error(&e);
                match health {
                    crate::component::HealthStatus::GrammarMissing => tracing::info!(
                        target: "codemark::ui",
                        bookmark_id = %bookmark_id,
                        "No grammar installed for this bookmark's language"
                    ),
                    crate::component::HealthStatus::Broken => tracing::warn!(
                        target: "codemark::ui",
                        bookmark_id = %bookmark_id,
                        "Query does not resolve, falling back to persisted path"
                    ),
                    crate::component::HealthStatus::NotCheckedOut => tracing::info!(
                        target: "codemark::git",
                        bookmark_id = %bookmark_id,
                        branch = ?self.active_checkout.branch(),
                        "Bookmark is on a branch no worktree has checked out"
                    ),
                    _ => tracing::warn!(
                        target: "codemark::ui",
                        bookmark_id = %bookmark_id,
                        error = %e,
                        "Live resolution error, falling back to persisted path"
                    ),
                }
                self.load_bookmark(db, bookmark_id, health);
            }
        }
    }

    /// Build a fully-computed bookmark preview using live (on-the-fly) resolution.
    ///
    /// Does all the expensive work — live resolution, file read, markdown
    /// rendering — and returns a [`PreviewPayload`] ready to apply with
    /// [`apply_preview`](Self::apply_preview). Returns `None` when the bookmark
    /// is missing or cannot be resolved live (caller falls back to the persisted
    /// path). This is a free-standing computation (no `&self`) so it can run on a
    /// background task as well as synchronously.
    ///
    /// Returns:
    /// - `Ok(Some(payload))` — live resolution succeeded.
    /// - `Ok(None)` — bookmark not found in the database.
    /// - `Err(Error::Resolution(_))` — the query does not resolve (Unmatched).
    /// - `Err(other)` — operational failure: file missing, parse error, … (Error).
    pub(crate) fn build_bookmark_preview(
        db: &Database,
        bookmark_id: &str,
        cache: &mut HashMap<CodemarkLanguage, ParseCache>,
        templates: PreviewTemplates<'_>,
        head: Option<&str>,
        on_runtime_worker: bool,
        checkout: &Checkout,
    ) -> Result<Option<Box<PreviewPayload>>, codemark_core::error::Error> {
        let Some(bm) = db.get_bookmark(bookmark_id).ok().flatten() else {
            return Ok(None);
        };
        let LiveLocation {
            abs_path,
            start_line,
            end_line,
            byte_range,
            source: code,
            status: live_status,
        } = Self::resolve_bookmark_live(&bm, db, cache, on_runtime_worker, checkout)?;

        let resolutions = db.list_resolutions(&bm.id, 100).unwrap_or_default();
        let extension = std::path::Path::new(&abs_path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("txt")
            .to_string();
        // Live resolution carries no persisted resolution, so the header uses
        // the bookmark's own relative path (matches `update_preview`).
        let relative_path = bm.file_path.clone();
        let repo_path = db.path().parent().unwrap_or_else(|| db.path());
        let collections = collection_names_for(db, &bm.id);
        let render = |tpl: &str| {
            render_bookmark_markdown_at(repo_path, &bm, &resolutions, &collections, tpl, head)
        };
        let info_markdown = render(templates.show);
        let details_markdown = render(templates.details);
        let comments_markdown = render(templates.comments);
        let query = bm.query.clone();

        let step = StepData {
            file_path: abs_path,
            line_number: start_line,
            line_end: Some(end_line),
            bookmark: bm,
            resolution: None,
            resolutions,
            health: crate::component::HealthStatus::from(live_status),
            // Live resolution succeeded, so the range reflects the current
            // location and is safe to highlight.
            resolved: true,
            byte_range: Some(byte_range),
            byte_range_source: Some(super::inline_threads::source_hash(&code)),
        };

        Ok(Some(Box::new(PreviewPayload {
            bookmark_id: bookmark_id.to_string(),
            step,
            code,
            extension,
            relative_path,
            info_markdown,
            details_markdown,
            comments_markdown,
            query,
        })))
    }

    /// Apply a pre-computed preview to the panels. Pure UI-thread work (no I/O):
    /// just assigns the already-rendered content, so it never blocks the loop.
    pub fn apply_preview(&mut self, payload: PreviewPayload) {
        self.finish_loading();

        let PreviewPayload {
            bookmark_id,
            step,
            code,
            extension,
            relative_path,
            info_markdown,
            details_markdown,
            comments_markdown,
            query,
        } = payload;

        let range = step.resolved.then_some((step.line_number, step.line_end));
        self.show_step_code(&bookmark_id, code, extension, relative_path, range);
        if let Some(md_panel) = self.steps.get_markdown_mut() {
            md_panel.set_markdown(info_markdown);
        }
        if let Some(query_preview) = self.steps.get_query_preview_mut() {
            query_preview.set_code(query);
            query_preview.set_extension(crate::component::highlight::QUERY_EXTENSION.to_string());
        }
        self.set_details_and_comments(details_markdown, comments_markdown);

        self.steps_data = vec![step];
        self.pager_total = 1;
        self.pager_current = 0;
        self.refresh_inline_comments();
        self.active_bookmark_id = Some(bookmark_id);
        self.active_tour_name = None;
        self.active_remote_tour_id = None;
        self.overview_active = false;
        self.overview_health = None;
        self.active_collection_id = None;
        // A single bookmark now owns the steps; drop any in-flight collection
        // resolve so its batch can't clobber this step.
        self.invalidate_pending_step_resolution();
    }

    /// Load a tour/collection for browsing, rendering the first step as fast as
    /// possible.
    ///
    /// Live-resolving every step up front (tree-sitter parse + git health
    /// projection per bookmark) is what made entering a collection lag before the
    /// first step even appeared. Instead this builds every step cheaply from
    /// persisted data (DB reads only — no parse, no git), live-resolves *only* the
    /// current step so what the user sees first is accurate, and renders. The
    /// caller then spawns [`BrowserLayout::spawn_collection_live_resolve`] to
    /// resolve the remaining steps off the UI thread; each result is patched back
    /// in via [`apply_step_live_updates`](Self::apply_step_live_updates), mirroring
    /// the `LiveHealthBatch` flow that fills the bookmark list dots.
    ///
    /// [`BrowserLayout::spawn_collection_live_resolve`]:
    ///   crate::browser::BrowserLayout::spawn_collection_live_resolve
    pub fn load_tour_live(
        &mut self,
        db: &Database,
        tour_name: &str,
        session_cache: &mut HashMap<CodemarkLanguage, ParseCache>,
    ) {
        self.load_tour_live_at(db, tour_name, session_cache, 0);
    }

    /// [`Self::load_tour_live`], opening on step `step` (clamped to the last
    /// step) and resolving *that* step live.
    ///
    /// A reload of the open collection (the rebuild on `FocusGained`) passes
    /// the current step, so the preview goes straight back to it with its
    /// live range. Reloading at step 0 and then paging back showed the
    /// current step from persisted data first, often with no range, so the
    /// cursor and scroll were reset when the live range arrived.
    pub fn load_tour_live_at(
        &mut self,
        db: &Database,
        tour_name: &str,
        session_cache: &mut HashMap<CodemarkLanguage, ParseCache>,
        step: usize,
    ) {
        let Some(collection) = db.get_collection_by_name(tour_name).ok().flatten() else {
            self.clear_preview_state(db);
            return;
        };
        self.load_collection_live_at(db, &collection, session_cache, StepTarget::Index(step));
    }

    /// [`Self::load_tour_live_at`] for a collection already looked up (names
    /// aren't unique, so a caller holding the collection keeps its identity),
    /// opening on `target`. With [`StepTarget::Bookmark`] the step is found
    /// in the same list the steps are built from; a bookmark that isn't one
    /// of them leaves the pane untouched and returns `false`.
    pub fn load_collection_live_at(
        &mut self,
        db: &Database,
        collection: &codemark_core::engine::bookmark::Collection,
        session_cache: &mut HashMap<CodemarkLanguage, ParseCache>,
        target: StepTarget<'_>,
    ) -> bool {
        let Ok(bookmarks) = db.list_bookmarks_in_collection(&collection.id) else {
            self.clear_preview_state(db);
            return false;
        };
        let step = match target {
            StepTarget::Index(step) => step,
            StepTarget::Bookmark(id) => match bookmarks.iter().position(|bm| bm.id == id) {
                Some(step) => step,
                None => return false,
            },
        };
        let tour_name = collection.name.as_str();

        let checkout = self.worktrees(db).checkout_for_collection(collection);
        tracing::debug!(
            target: "codemark::git",
            collection = %collection.name,
            branch = ?checkout.branch(),
            worktree = ?checkout.worktree_root(),
            "collection checkout"
        );

        // Cheap build: persisted location + persisted health for every step, no
        // tree-sitter parse and no git projection.
        let mut new_steps: Vec<StepData> =
            bookmarks.into_iter().map(|bm| Self::build_step_persisted(db, bm, &checkout)).collect();

        if new_steps.is_empty() {
            self.clear_preview_state(db);
            return false;
        }

        // Resolve only the step being opened live so the initially-shown code +
        // health are accurate immediately; the rest are corrected by the
        // background resolve the caller spawns.
        let step = step.min(new_steps.len() - 1);
        Self::resolve_step_live_into(&mut new_steps[step], db, session_cache, &checkout);
        self.active_checkout = checkout;

        self.steps_data = new_steps;
        self.pager_total = self.steps_data.len();
        self.pager_current = step;
        self.active_tour_name = Some(tour_name.to_string());
        self.active_bookmark_id = None;
        self.active_remote_tour_id = None;
        self.active_repo_root = Self::repo_root_of(db);
        self.overview_active = false;
        self.overview_health = None;
        self.active_collection_id = None;
        // Bump the generation so a background resolve batch from a previously
        // open collection is dropped when it arrives.
        self.invalidate_pending_step_resolution();
        self.update_preview(db);
        true
    }

    /// Build a step from persisted data only — the bookmark's stored resolutions
    /// and last-known-good location, plus the cheap persisted health mapping.
    ///
    /// No tree-sitter parse and no git projection, so this is safe to call for
    /// every step of a collection synchronously. `resolved` is `false` because
    /// the location came from the persisted snapshot rather than a live resolve;
    /// [`resolve_step_live_into`](Self::resolve_step_live_into) (current step) and
    /// the background resolve (remaining steps) upgrade it.
    fn build_step_persisted(db: &Database, bm: Bookmark, checkout: &Checkout) -> StepData {
        let resolutions = db.list_resolutions(&bm.id, 100).unwrap_or_default();
        let (file_path, line_number, line_end, resolution) =
            Self::persisted_step_location(db, &bm, checkout);
        let health = persisted_bookmark_health(bm.health);
        StepData {
            file_path,
            line_number,
            line_end,
            bookmark: bm,
            resolution,
            resolutions,
            health,
            resolved: false,
            byte_range: None,
            byte_range_source: None,
        }
    }

    /// Compute a step's location from its persisted preview resolution, falling
    /// back to the bookmark's stored file path when none is available. Returns
    /// `(abs_file_path, line_number, line_end, resolution)` with 0-indexed lines.
    ///
    /// Shared by the cheap [`build_step_persisted`](Self::build_step_persisted)
    /// and the background resolve's failure fallback so the two stay in sync.
    pub(super) fn persisted_step_location(
        db: &Database,
        bm: &Bookmark,
        checkout: &Checkout,
    ) -> (String, usize, Option<usize>, Option<Resolution>) {
        let mut line_number = 0;
        let mut line_end = None;
        let mut file_path = bm.file_path.clone();
        let resolution = db.get_preview_resolution(&bm.id).ok().flatten();

        if let Some(ref res) = resolution {
            if let Some(fp) = res.file_path.as_ref() {
                file_path = fp.clone();
            }
            if let Some(lr) = res.line_range.as_ref() {
                let parts: Vec<&str> = lr.split('-').collect();
                if let (Some(start), Some(end)) = (
                    parts.first().and_then(|s| s.parse::<usize>().ok()),
                    parts.get(1).and_then(|s| s.parse::<usize>().ok()),
                ) {
                    line_number = start.saturating_sub(1);
                    line_end = Some(end.saturating_sub(1));
                } else if let Some(start) = parts.first().and_then(|s| s.parse::<usize>().ok()) {
                    line_number = start.saturating_sub(1);
                }
            }
        }

        let abs = checkout
            .path_of(&file_path, db.path())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or(file_path);
        (abs, line_number, line_end, resolution)
    }

    /// Live-resolve a single step in place, upgrading its location + health from
    /// the persisted snapshot to a current-disk resolution. On failure the
    /// persisted location is left untouched (`resolved` stays `false`), but the
    /// health is still projected so the pager dot is accurate. Runs on the UI
    /// event loop (`on_runtime_worker = true`).
    fn resolve_step_live_into(
        step: &mut StepData,
        db: &Database,
        session_cache: &mut HashMap<CodemarkLanguage, ParseCache>,
        checkout: &Checkout,
    ) {
        match Self::resolve_bookmark_live(&step.bookmark, db, session_cache, true, checkout) {
            Ok(live) => {
                step.file_path = live.abs_path;
                step.line_number = live.start_line;
                step.line_end = Some(live.end_line);
                step.resolved = true;
                step.byte_range = Some(live.byte_range);
                step.byte_range_source = Some(super::inline_threads::source_hash(&live.source));
                step.health = crate::component::HealthStatus::from(live.status);
            }
            Err(e) => {
                step.health = crate::component::HealthStatus::from_resolution_error(&e);
            }
        }
    }

    /// Snapshot the current steps' `(index, bookmark)` pairs for a background live
    /// resolve. Paired with the current [`collection_generation`](Self::collection_generation)
    /// so the resulting batch can be dropped if the user has since opened another
    /// collection.
    pub fn steps_resolve_input(&self) -> Vec<(usize, Bookmark)> {
        self.steps_data.iter().enumerate().map(|(i, s)| (i, s.bookmark.clone())).collect()
    }

    /// Apply a batch of background-resolved step updates, patching each step's
    /// location + health by index. If the update for the *current* step actually
    /// changed its location, re-render the code pane inline so the correction is
    /// visible; the markdown is unaffected (it renders from persisted resolutions,
    /// not the live range) so it is left as-is.
    pub fn apply_step_live_updates(&mut self, updates: Vec<StepLiveUpdate>) {
        let mut current_changed = false;
        for u in updates {
            let is_current = u.index == self.pager_current;
            let Some(step) = self.steps_data.get_mut(u.index) else { continue };
            let location_changed = step.file_path != u.file_path
                || step.line_number != u.line_number
                || step.line_end != u.line_end
                || step.resolved != u.resolved
                || step.byte_range != u.byte_range;
            step.file_path = u.file_path;
            step.line_number = u.line_number;
            step.line_end = u.line_end;
            step.resolved = u.resolved;
            step.byte_range = u.byte_range;
            step.byte_range_source = u.byte_range_source;
            step.health = u.health;
            if is_current && location_changed {
                current_changed = true;
            }
        }
        if current_changed {
            self.update_step_code();
        }
    }

    /// Resolve a bookmark on-the-fly using tree-sitter, returning where its
    /// code is now as a [`LiveLocation`]. Line numbers are 0-indexed (from
    /// tree-sitter `Point.row`); `source` is the file's contents, returned
    /// from the parse cache so callers don't read the file a second time.
    ///
    /// The session [`ParseCache`] is reused across selections and invalidates by
    /// mtime, so scrolling through bookmarks in the same (unchanged) file is a
    /// cache hit — no disk read, no re-parse. External edits are still picked up
    /// because the mtime changes.
    ///
    /// `on_runtime_worker` selects how the async resolution future is driven to
    /// completion. When called from a Tokio runtime worker thread (the UI event
    /// loop) it must use `block_in_place` so the worker isn't blocked; when
    /// called from a `spawn_blocking` thread (the background preview task)
    /// `block_in_place` would panic, so we drive the future with a plain
    /// `block_on` instead.
    pub(super) fn resolve_bookmark_live(
        bm: &Bookmark,
        db: &Database,
        session_cache: &mut HashMap<CodemarkLanguage, ParseCache>,
        on_runtime_worker: bool,
        checkout: &Checkout,
    ) -> std::result::Result<LiveLocation, codemark_core::error::Error> {
        // A file in no checkout outranks a missing grammar: installing the
        // grammar wouldn't make it readable.
        checkout.ensure_present(bm, db.path())?;
        // Propagated as-is rather than rewrapped: `Error::GrammarNotInstalled`
        // is what lets the caller show "No grammar" instead of "Unmatched",
        // and flattening it into `Error::Input` would throw that away.
        let language = bm.grammar()?;

        // Get or create a ParseCache for this language
        let cache = match session_cache.entry(language.clone()) {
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
        let provider = provider.as_ref();
        let handle = tokio::runtime::Handle::current();

        // Resolve, then pull the source straight out of the cache (a hit, since
        // resolution just parsed this file) to avoid a second disk read.
        let resolve = async {
            let result =
                live_resolution::resolve_transient(bm, cache, language, db.path(), provider)
                    .await?;
            let live_status = result.live_status();

            // Treat Failed resolutions as errors so callers fall back to persisted snapshots
            if live_status == live_resolution::LiveUIStatus::Broken {
                return Err(codemark_core::error::Error::Resolution(
                    "bookmark code not found in current file".into(),
                ));
            }

            // Parse through the provider with the unresolved main-checkout
            // path (it re-roots); show and open the file where it lives.
            let main_path =
                codemark_core::git::context::main_checkout_path(&result.file_path, db.path())?;
            let (_tree, source) = cache.get_or_parse(&main_path, provider).await?;
            let abs_path = checkout.path_of(&result.file_path, db.path())?;

            Ok::<_, codemark_core::error::Error>(LiveLocation {
                abs_path: abs_path.to_string_lossy().to_string(),
                start_line: result.start_line,
                end_line: result.end_line,
                byte_range: result.byte_range,
                source: source.clone(),
                status: live_status,
            })
        };

        if on_runtime_worker {
            // On a runtime worker thread (UI loop): yield the worker while blocking.
            tokio::task::block_in_place(|| handle.block_on(resolve))
        } else {
            // On a spawn_blocking thread: block_in_place would panic, so block directly.
            handle.block_on(resolve)
        }
    }

    /// Clear the preview state (used when a bookmark cannot be loaded).
    ///
    /// Also clears rendered panels so stale content from a previous bookmark
    /// does not remain visible.
    /// Repo root of a database (the parent of its `.codemark` dir) as a string
    /// matching `PanelItem::repo_root()`. `None` for in-memory or degenerate paths
    /// (which resolve to the focused repo).
    /// The branch → worktree map for `db`'s repo, from the shared
    /// [`worktree_cache`](super::worktree_cache).
    pub fn worktrees(&mut self, db: &Database) -> std::sync::Arc<Worktrees> {
        super::worktree_cache::for_db(db.path())
    }

    /// Forget the listed worktrees so the next lookup sees branches checked
    /// out (or removed) since. Called on `FocusGained`.
    pub fn invalidate_worktrees(&mut self) {
        super::worktree_cache::invalidate();
    }

    /// Where to read a single bookmark's file (see
    /// [`Worktrees::checkout_for_bookmark`]). Main when the bookmark is gone.
    pub fn checkout_for_bookmark(&mut self, db: &Database, bookmark_id: &str) -> Checkout {
        match db.get_bookmark(bookmark_id).ok().flatten() {
            Some(bm) => self.worktrees(db).checkout_for_bookmark(db, &bm),
            None => Checkout::Main,
        }
    }

    pub(super) fn repo_root_of(db: &Database) -> Option<String> {
        db.path().parent().and_then(|p| p.parent()).map(|p| p.to_string_lossy().to_string())
    }

    pub fn clear_preview_state(&mut self, db: &Database) {
        self.active_checkout = Checkout::Main;
        self.steps_data.clear();
        self.pager_total = 0;
        self.pager_current = 0;
        self.active_bookmark_id = None;
        self.active_tour_name = None;
        self.active_remote_tour_id = None;
        self.active_repo_root = None;
        self.overview_active = false;
        self.overview_health = None;
        self.active_collection_id = None;
        // The steps are gone; drop any in-flight collection resolve so its batch
        // can't repopulate stale steps.
        self.invalidate_pending_step_resolution();
        self.overview.set_markdown(String::new());

        // Clear the rendered preview panels so old content doesn't linger
        self.shown_preview = None;
        self.shown_preview_base = None;
        if let Some(preview) = self.steps.get_step_preview_mut() {
            preview.set_code(String::new());
            preview.set_file_header(None);
        }
        if let Some(md_panel) = self.steps.get_markdown_mut() {
            md_panel.set_markdown(String::new());
        }
        if let Some(query_preview) = self.steps.get_query_preview_mut() {
            query_preview.set_code(String::new());
        }
        self.set_details_and_comments(String::new(), String::new());

        // Still call update_preview for any additional side effects
        self.update_preview(db);
    }

    /// What the pane shows, as the `active_*` fields a panel refresh reloads it
    /// from. Bookmark creation mode takes this on entry and puts it back on
    /// leaving, so the refresh that follows reopens what was on screen.
    pub fn active_snapshot(&self) -> ActiveSnapshot {
        ActiveSnapshot {
            bookmark_id: self.active_bookmark_id.clone(),
            tour_name: self.active_tour_name.clone(),
            remote_tour_id: self.active_remote_tour_id.clone(),
            repo_root: self.active_repo_root.clone(),
            overview_active: self.overview_active,
            collection_id: self.active_collection_id.clone(),
            collection_source: self.active_collection_source.clone(),
            pager_current: self.pager_current,
            steps_tab: self.steps.tabs.selected_index(),
            details_tab: self.details.tabs.selected_index(),
            focused: self.focused,
            preview: self.steps.get_step_preview().cloned(),
            shown_preview: self.shown_preview,
            shown_preview_base: self.shown_preview_base,
            reading: ReadingPositions(self.markdown_panels().into_iter().cloned().collect()),
        }
    }

    /// Put back where the markdown panels were scrolled to: those showing
    /// what they showed then (a refresh reloads them from the top).
    pub fn restore_reading(&mut self, saved: ReadingPositions) {
        for (panel, saved) in self.markdown_panels_mut().into_iter().zip(&saved.0) {
            panel.keep_position_of(saved);
        }
    }

    /// The overview, then each tab's markdown panel, in a fixed order.
    fn markdown_panels(&self) -> Vec<&MarkdownPanel> {
        let tabs = self.steps.panels.iter().chain(&self.details.panels);
        std::iter::once(&self.overview)
            .chain(tabs.filter_map(|panel| match panel {
                crate::browser::TabContent::Markdown(md) => Some(md),
                _ => None,
            }))
            .collect()
    }

    fn markdown_panels_mut(&mut self) -> Vec<&mut MarkdownPanel> {
        let tabs = self.steps.panels.iter_mut().chain(&mut self.details.panels);
        std::iter::once(&mut self.overview)
            .chain(tabs.filter_map(|panel| match panel {
                crate::browser::TabContent::Markdown(md) => Some(md),
                _ => None,
            }))
            .collect()
    }

    /// Put back an [`ActiveSnapshot`]. Only the fields: the caller refreshes
    /// the panels to load what they name.
    pub fn restore_active(&mut self, snapshot: ActiveSnapshot) {
        self.active_bookmark_id = snapshot.bookmark_id;
        self.active_tour_name = snapshot.tour_name;
        self.active_remote_tour_id = snapshot.remote_tour_id;
        self.active_repo_root = snapshot.repo_root;
        self.overview_active = snapshot.overview_active;
        self.active_collection_id = snapshot.collection_id;
        self.active_collection_source = snapshot.collection_source;
        self.pager_current = snapshot.pager_current;
        self.steps.tabs.set_selected(snapshot.steps_tab);
        self.details.tabs.set_selected(snapshot.details_tab);
        match snapshot.focused {
            RightPaneFocus::Details => self.focus_details(),
            RightPaneFocus::Steps | RightPaneFocus::Comments => self.focus_steps(),
        }
        if let Some(mut saved) = snapshot.preview
            && let Some(preview) = self.steps.get_step_preview_mut()
        {
            // The theme may have changed since (Settings re-themes the live
            // preview): keep the saved cursor and scroll, not its colors.
            if !std::sync::Arc::ptr_eq(saved.theme(), preview.theme()) {
                saved.set_theme(std::sync::Arc::clone(preview.theme()));
            }
            *preview = saved;
            self.shown_preview = snapshot.shown_preview;
            self.shown_preview_base = snapshot.shown_preview_base;
        }
    }

    /// Show a plain file, belonging to no bookmark: bookmark creation mode's
    /// preview. Clears whatever was shown (bookmark, steps, overview) and puts
    /// the cursor on the first line under `header`.
    pub fn show_file(&mut self, db: &Database, code: String, extension: String, header: String) {
        self.clear_preview_state(db);
        self.steps.tabs.set_selected(0);
        if let Some(preview) = self.steps.get_step_preview_mut() {
            preview.set_code_keyed(code, extension);
            preview.set_file_header(Some(header));
            preview.jump_to_line(0);
        }
        self.set_details_and_comments(String::new(), String::new());
    }

    /// Show only the code, in a single "File" tab with no Details pane
    /// (bookmark creation mode), or go back to the usual tabs. The first
    /// tab's browse label is the caller's to restore.
    pub fn set_file_only(&mut self, on: bool) {
        self.file_only = on;
        if on {
            self.steps.tabs.set_visible_count(1);
            self.steps.tabs.set_tab_label(0, "File");
            self.focus_steps();
        } else {
            self.steps.tabs.set_visible_count(self.steps.tabs.len());
        }
    }

    /// Whether the Details pane is hidden whatever its size: collections
    /// have no notes or comments, and creation mode shows the code alone.
    pub fn details_hidden(&self) -> bool {
        self.overview_active || self.file_only
    }

    /// Load a live collection overview for the given collection ID.
    ///
    /// Renders collection metadata (description, health, tags, links, and the
    /// ordered list of steps) into the overview panel, which replaces the steps
    /// panel in the main area while browsing collections. This is shown *before*
    /// a collection is entered with Enter; entering loads the per-step code
    /// previews via [`load_tour_live`].
    pub fn load_collection_overview(&mut self, db: &Database, collection_id: &str) {
        let Some(collection) = db.get_collection_by_id(collection_id).ok().flatten() else {
            self.clear_preview_state(db);
            return;
        };

        let bookmarks = db.list_bookmarks_in_collection(&collection.id).unwrap_or_default();
        let tags = db
            .list_tags_for_collection(&collection.id)
            .unwrap_or_default()
            .into_iter()
            .map(|t| t.tag)
            .collect::<Vec<_>>();
        let links = db.list_links_for_collection(&collection.id).unwrap_or_default();

        let markdown = templates::render_collection_overview_with_template(
            &self.cached_collection_overview_template,
            &collection,
            &bookmarks,
            tags,
            &links,
        )
        .unwrap_or_else(|e| format!("# {}\n\nError rendering overview: {}", collection.name, e));

        // Reloading the overview already on screen (a refresh on refocus) keeps
        // its scroll and focused link; `set_markdown` would reset both. The
        // styled text is still rebuilt, as the theme may have changed.
        if self.overview_active && self.overview.markdown() == markdown {
            self.overview.invalidate_styles();
        } else {
            self.overview.set_markdown(markdown);
        }
        self.overview_active = true;
        self.overview_health = collection.health.map(|h| match h {
            codemark_core::engine::bookmark::CollectionHealth::Active => {
                crate::component::HealthStatus::Healthy
            }
            codemark_core::engine::bookmark::CollectionHealth::Drifted => {
                crate::component::HealthStatus::Drifted
            }
            codemark_core::engine::bookmark::CollectionHealth::Stale => {
                crate::component::HealthStatus::Broken
            }
        });
        self.active_collection_id = Some(collection.id.clone());
        self.active_collection_source = collection.imported_from_url.clone();

        // Clear the Details pane so stale annotations from a previously viewed
        // bookmark don't linger beneath the overview.
        self.set_details_and_comments(String::new(), String::new());

        // No per-step code preview while showing the overview.
        self.steps_data.clear();
        self.pager_total = 0;
        self.pager_current = 0;
        // Dropping the steps invalidates any in-flight collection resolve.
        self.invalidate_pending_step_resolution();
        self.active_tour_name = Some(collection.name.clone());
        self.active_bookmark_id = None;
        self.active_remote_tour_id = None;
        self.active_repo_root = Self::repo_root_of(db);
    }

    /// Load an overview for a remote (not-yet-pulled) tour into the overview
    /// panel. Mirrors [`load_collection_overview`](Self::load_collection_overview)
    /// but renders server-supplied metadata (title, author, repo, updated) so the
    /// user can preview a tour before pulling it. There is no per-step code
    /// preview because the tour's bookmarks aren't available locally yet.
    pub fn load_tour_overview(&mut self, tour: &codemark_core::sync::RemoteTourSummary) {
        let markdown = templates::render_remote_tour_overview(tour);

        self.overview.set_markdown(markdown);
        self.overview_active = true;
        self.overview_health = None;
        self.active_collection_id = None;

        // Clear the Details pane so stale annotations from a previously viewed
        // bookmark don't linger beneath the overview.
        self.set_details_and_comments(String::new(), String::new());

        // No per-step code preview while showing a remote tour overview.
        self.steps_data.clear();
        self.pager_total = 0;
        self.pager_current = 0;
        // Dropping the steps invalidates any in-flight collection resolve.
        self.invalidate_pending_step_resolution();
        self.active_tour_name = None;
        self.active_bookmark_id = None;
        // A remote overview has no local repo db; resolve via the focused repo.
        self.active_repo_root = None;
        // Remember which remote tour is shown so a later refresh can restore this
        // overview instead of falling back to the first local collection.
        self.active_remote_tour_id = Some(tour.tour_id.clone());
    }

    /// Load a tour and its steps from the database.
    pub fn load_tour(&mut self, db: &Database, tour_name: &str) {
        let Some(collection) = db.get_collection_by_name(tour_name).ok().flatten() else {
            // Collection not found - clear stale preview state
            self.clear_preview_state(db);
            return;
        };
        self.active_checkout = self.worktrees(db).checkout_for_collection(&collection);

        let Ok(bookmarks) = db.list_bookmarks_in_collection(&collection.id) else {
            // Failed to load bookmarks - clear stale preview state
            self.clear_preview_state(db);
            return;
        };

        {
            let mut new_steps = Vec::new();
            for bm in bookmarks {
                let mut line_number = 0;
                let mut line_end = None;
                let mut file_path = bm.file_path.clone();

                // Get the best resolution for preview (from nearest ancestor commit)
                let resolution = db.get_preview_resolution(&bm.id).ok().flatten();

                // Get all resolutions for showing full history
                let resolutions = db.list_resolutions(&bm.id, 100).unwrap_or_default();

                // Extract line_range and file_path from the resolution
                if let Some(ref res) = resolution {
                    if let Some(fp) = res.file_path.as_ref() {
                        file_path = fp.clone();
                    }
                    if let Some(lr) = res.line_range.as_ref() {
                        let parts: Vec<&str> = lr.split('-').collect();
                        if let (Some(start), Some(end)) = (
                            parts.first().and_then(|s| s.parse::<usize>().ok()),
                            parts.get(1).and_then(|s| s.parse::<usize>().ok()),
                        ) {
                            line_number = start.saturating_sub(1);
                            line_end = Some(end.saturating_sub(1));
                        } else if let Some(start) =
                            parts.first().and_then(|s| s.parse::<usize>().ok())
                        {
                            line_number = start.saturating_sub(1);
                        }
                    }
                }

                // Resolve absolute path
                if let Ok(abs_path) = self.active_checkout.path_of(&file_path, db.path()) {
                    let health = bookmark_health(&bm, db, self.cached_head_commit.as_deref());
                    new_steps.push(StepData {
                        file_path: abs_path.to_string_lossy().to_string(),
                        line_number,
                        line_end,
                        bookmark: bm,
                        resolution,
                        resolutions,
                        health,
                        // Persisted (non-live) load: keep highlighting the stored
                        // range as before.
                        resolved: true,
                        byte_range: None,
                        byte_range_source: None,
                    });
                }
            }

            if !new_steps.is_empty() {
                self.steps_data = new_steps;
                self.pager_total = self.steps_data.len();
                self.pager_current = 0;
                self.active_tour_name = Some(tour_name.to_string());
                self.active_bookmark_id = None;
                self.active_remote_tour_id = None;
                self.active_repo_root = Self::repo_root_of(db);
                self.overview_active = false;
                self.overview_health = None;
                self.active_collection_id = None;
                // Persisted (non-live) reload replaces the steps; drop any
                // in-flight collection resolve so its batch can't clobber them.
                self.invalidate_pending_step_resolution();
                self.update_preview(db);
            } else {
                // Clear the right-pane state when no steps are available
                self.clear_preview_state(db);
            }
        }
    }

    /// Generate markdown for a bookmark using a specific template.
    pub fn generate_markdown(
        &self,
        db: &Database,
        bm: &Bookmark,
        resolutions: &[Resolution],
        template: &str,
        current_head: Option<&str>,
    ) -> String {
        // Select the appropriate cached template to avoid repeated disk reads
        let template_content = match template {
            templates::SHOW_TEMPLATE => &self.cached_show_template,
            templates::DETAILS_TEMPLATE => &self.cached_details_template,
            templates::COMMENTS_TEMPLATE => &self.cached_comments_template,
            _ => {
                // Fallback for unknown templates (shouldn't happen in normal use)
                return format!(
                    "# Bookmark: {}\n\nError: Unknown template {}",
                    &bm.id[..8.min(bm.id.len())],
                    template
                );
            }
        };

        render_bookmark_markdown(db, bm, resolutions, template_content, current_head)
    }

    /// Render the right pane.
    ///
    /// # Arguments
    /// * `area` - The area to render in
    /// * `buf` - The buffer to render to
    /// * `size` - The preview layout: whether the details pane is hidden
    ///   (preview + pagination only; the pagination widget stays visible
    ///   regardless), below the preview, or beside it.
    /// * `details_size` - Current size mode for the details pane
    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        size: RightPaneSize,
        details_size: DetailsPaneSize,
    ) {
        self.render_with(area, buf, size, details_size, false);
    }

    /// [`Self::render`], squashing the unfocused details pane to its one-line
    /// title bar when `force_squash` (the portrait layout) or when the pane is
    /// shorter than [`DETAILS_SQUASH_BELOW_ROWS`].
    pub fn render_with(
        &self,
        area: Rect,
        buf: &mut Buffer,
        size: RightPaneSize,
        details_size: DetailsPaneSize,
        force_squash: bool,
    ) {
        self.last_area.set(area);

        // Collections have no notes or comments, so the details pane (Details /
        // Comments tabs) is meaningless while previewing a collection overview.
        // Hide it until the collection is entered and per-bookmark previews load.
        let hide_details = size.hides_details() || self.details_hidden();
        let beside = size.details_beside() && !hide_details;
        self.side_comments.set(beside);
        if let Some(preview) = self.steps.get_step_preview() {
            preview.set_beside(beside);
            preview.set_rail_focused(self.rail_has_focus());
            if !beside {
                preview.invalidate_rail();
            }
        }
        if beside {
            self.render_side_by_side(area, buf);
            return;
        }

        // When the details block isn't drawn, clear its hit-test caches so a
        // click/scroll can't reach the hidden Details panel through areas left
        // over from a layout where it was visible. `handle_event` dispatches
        // mouse input to `self.details` and reads `last_details_area` directly.
        if hide_details {
            self.last_details_area.set(Rect::default());
            self.details.invalidate_area();
        }

        if !hide_details && details_size.is_expanded() {
            // Details takes the full right-pane area (steps/pager hidden), so
            // clear the Steps hit-test area or a click/scroll could still reach
            // the now-hidden Steps panel through its stale rectangle.
            self.steps.invalidate_area();
            self.render_details_block(area, buf);
            return;
        }

        // Stacked, the details expand only while they actually hold focus: the
        // right pane remembers Details as its focus after Tab moves on to the
        // lists, and the expanded pane would then linger under the preview.
        let details_focused = if force_squash {
            self.details.focused
        } else {
            self.focused == RightPaneFocus::Details
        };
        let squash_details = force_squash || area.height < DETAILS_SQUASH_BELOW_ROWS;
        let info_height = if force_squash {
            // Stacked, the details pane is a title bar under the preview until
            // focused, then the standard section height (like the lists).
            if details_focused { super::left_pane::STACKED_SECTION_ROWS } else { 1 }
        } else if details_focused {
            self.info_config.max
        } else if squash_details {
            1
        } else {
            self.info_config.min
        };

        // If only one step, hide the pager. In preview-only mode the details
        // pane collapses to zero height but the pager is kept.
        let pager_height = if self.pager_total > 1 { 1 } else { 0 };
        let details_height = if hide_details { 0 } else { info_height };
        // Squashed with the details focused, the two swap roles: the steps
        // collapse to their title bar and the details fill the pane, so the
        // preview stays reachable (by click or Tab) instead of being crowded
        // out by the expanded details.
        //
        // Stacked, the preview instead stays expanded under the lists while the
        // details take their standard height below it, keeping at least one
        // line of code (`Min` outranks the details' `Length`), so every section
        // of the single column stays on screen as Tab walks it.
        let steps_collapsed = squash_details && !force_squash && !hide_details && details_focused;
        let constraints = if steps_collapsed {
            vec![Constraint::Length(1), Constraint::Length(pager_height), Constraint::Min(0)]
        } else if force_squash && details_focused && !hide_details {
            vec![
                Constraint::Min(STACKED_MIN_PREVIEW_ROWS),
                Constraint::Length(pager_height),
                Constraint::Length(details_height),
            ]
        } else {
            vec![
                Constraint::Min(0),
                Constraint::Length(pager_height),
                Constraint::Length(details_height),
            ]
        };

        // Split vertically: steps (flex), pager (1 row or 0), details (dynamic height)
        let chunks =
            Layout::default().direction(Direction::Vertical).constraints(constraints).split(area);

        // Render the collection overview (live collection browsing) or the
        // steps tabbed panel (single bookmark / entered tour).
        if self.overview_active {
            self.render_overview_block(chunks[0], buf);
        } else if steps_collapsed {
            self.steps.health_label.set(self.preview_health());
            self.steps.render_collapsed(chunks[0], buf);
        } else {
            self.steps.health_label.set(self.preview_health());
            self.render_steps_or_loading(chunks[0], buf);
        }

        // Render pager if needed
        if self.pager_total > 1 {
            use crate::component::Pager;
            let health = self.steps_data.iter().map(|step| step.health).collect();
            let pager = Pager::new(self.pager_total, self.pager_current).with_health(health);
            pager.render(chunks[1], buf);
        }

        if !hide_details {
            if chunks[2].height < 3 {
                // Squashed: the title bar still records `last_details_area`
                // so a click on it focuses (and so expands) the details pane.
                self.last_details_area.set(chunks[2]);
                self.details.render_collapsed(chunks[2], buf);
            } else {
                self.render_details_block(chunks[2], buf);
            }
        }
    }

    /// Borrow the markdown panel backing one of the bottom details tabs
    /// (`DETAILS_TAB_INDEX` or `COMMENTS_TAB_INDEX`). Returns `None` if the tab
    /// isn't a markdown panel, so callers can update content without depending
    /// on the positional layout of `new_details_comments`.
    fn details_markdown_mut(&mut self, tab_index: usize) -> Option<&mut MarkdownPanel> {
        match self.details.panels.get_mut(tab_index) {
            Some(crate::browser::TabContent::Markdown(md)) => Some(md),
            _ => None,
        }
    }

    /// Set the markdown for both bottom details tabs in one call.
    fn set_details_and_comments(&mut self, details_markdown: String, comments_markdown: String) {
        if let Some(md) = self.details_markdown_mut(DETAILS_TAB_INDEX) {
            md.set_markdown(details_markdown);
        }
        if let Some(md) = self.details_markdown_mut(COMMENTS_TAB_INDEX) {
            md.set_markdown(comments_markdown);
        }
    }

    /// The side-by-side layout: one frame around the code and, on its right,
    /// its comment list, so they read as a single viewport scrolling
    /// together. The list only accompanies the code: with the Info or Query
    /// tab the content takes the whole frame. The pager sits under it, then
    /// the details pane with its Details tab only (the Comments tab is the
    /// list).
    fn render_side_by_side(&self, area: Rect, buf: &mut Buffer) {
        let pager_height = if self.pager_total > 1 { 1 } else { 0 };
        let details_height = if self.focused == RightPaneFocus::Details {
            self.info_config.max
        } else {
            self.info_config.min
        };
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(pager_height),
                Constraint::Length(details_height),
            ])
            .split(area);
        let frame = rows[0];
        if self.pager_total > 1 {
            use crate::component::Pager;
            let health = self.steps_data.iter().map(|step| step.health).collect();
            let pager = Pager::new(self.pager_total, self.pager_current).with_health(health);
            pager.render(rows[1], buf);
        }
        self.last_details_area.set(rows[2]);
        self.details.render_single_tab(rows[2], buf, DETAILS_TAB_INDEX);

        let Some(preview) = self.rail_preview() else {
            if let Some(preview) = self.steps.get_step_preview() {
                preview.invalidate_rail();
            }
            self.last_rail_area.set(Rect::default());
            self.render_steps_or_loading(frame, buf);
            return;
        };

        let inner = Block::bordered().inner(frame);
        // Wide enough for a readable bubble, never more than half the view.
        let side_width = (inner.width * 2 / 5).clamp(30, 72).min(inner.width / 2);
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(1),
                Constraint::Length(side_width),
            ])
            .split(inner);
        let (code, divider, rail) = (columns[0], columns[1], columns[2]);
        // The list's width sets the preview's scroll range, so give it before
        // the preview draws.
        preview.set_rail_width(rail.width);

        // One frame for both: focused when either side has focus.
        let focused = self.steps.focused || self.rail_has_focus();
        self.steps.health_label.set(self.preview_health());
        self.steps.render_frame_as(frame, buf, focused);
        if let Some(panel) = self.steps.panels.get(self.steps.tabs.selected_index()) {
            panel.render(code, buf);
        }
        render_split_divider(divider, buf);

        // The preview drew its code just now, so the list lines up with it.
        self.last_rail_area.set(rail);
        preview.render_rail(rail, buf);
        if let Some(hint) = preview.picked_thread_hint() {
            render_border_hint(frame, buf, &hint);
        }
    }

    /// The code preview the side panel lists threads for, when it is the one
    /// on screen (not loading, not the Info or Query tab).
    fn rail_preview(&self) -> Option<&crate::component::CodePreview> {
        if self.loading || self.overview_active || self.steps.tabs.selected_index() != 0 {
            return None;
        }
        self.steps.get_step_preview()
    }

    /// Select the details pane's Details tab: beside the code the bottom
    /// pane shows only that one (its Comments tab is the list).
    pub fn show_details_tab(&mut self) {
        self.details.tabs.set_selected(DETAILS_TAB_INDEX);
    }

    /// Focus the comment list beside the code, when it is shown; otherwise
    /// the steps.
    pub fn focus_comments(&mut self) {
        if !self.side_comments.get() || self.rail_preview().is_none() {
            self.focus_steps();
            return;
        }
        self.focused = RightPaneFocus::Comments;
        self.comments_focus = true;
        self.steps.set_focus(false);
        self.details.set_focus(false);
        self.overview.set_focus(false);
    }

    /// Whether a thread is picked in the comment list beside the code, so
    /// its keys belong in the key bar. Returns whether it has replies to fold.
    pub fn side_thread_picked(&self) -> Option<bool> {
        let preview = self.rail_preview().filter(|_| self.side_comments.get())?;
        preview.picked_thread_hint()?;
        Some(preview.picked_thread_has_replies())
    }

    /// Route the `/` query to the preview that has focus — the overview, the
    /// active steps tab (also while the comment list beside the code has
    /// focus) or the active details tab — and clear every other preview's
    /// search, so `n` / `N` only change meaning where the query is shown.
    pub fn apply_search(&mut self, query: &str) {
        let overview = self.overview_active;
        let details = !overview && self.focused == RightPaneFocus::Details;
        let steps = !overview && !details;
        self.overview.set_search(if overview { query } else { "" });
        let active = self.steps.tabs.selected_index();
        for (i, panel) in self.steps.panels.iter_mut().enumerate() {
            panel.set_search(if steps && i == active { query } else { "" });
        }
        let active = self.details.tabs.selected_index();
        for (i, panel) in self.details.panels.iter_mut().enumerate() {
            panel.set_search(if details && i == active { query } else { "" });
        }
    }

    /// Whether the preview with focus has an active `/` search, so `n` / `N`
    /// cycle its matches (see [`Self::apply_search`]).
    pub fn search_active(&self) -> bool {
        if self.overview_active {
            return self.overview.search_active();
        }
        let panel = if self.focused == RightPaneFocus::Details {
            self.details.panels.get(self.details.tabs.selected_index())
        } else {
            self.steps.panels.get(self.steps.tabs.selected_index())
        };
        match panel {
            Some(crate::browser::TabContent::Preview(p)) => p.search_active(),
            Some(crate::browser::TabContent::Markdown(p)) => p.search_active(),
            _ => false,
        }
    }

    /// Whether the code preview with focus (any tab showing one, in the
    /// steps or details section) is in a mode Esc leaves first: visual
    /// selection or the column cursor, ahead of clearing its search.
    pub fn preview_wants_esc(&self) -> bool {
        let panel = match self.focused {
            _ if self.overview_active => return false,
            RightPaneFocus::Steps => self.steps.panels.get(self.steps.tabs.selected_index()),
            RightPaneFocus::Details => self.details.panels.get(self.details.tabs.selected_index()),
            // Keys go to the comment list, not the preview.
            RightPaneFocus::Comments => return false,
        };
        matches!(panel, Some(crate::browser::TabContent::Preview(p)) if p.has_mode_to_escape())
    }

    /// The code preview with focus (any tab showing one, in the steps or
    /// details section): `Some(in_selection_mode)`, or `None` when keys go
    /// elsewhere (the overview, a markdown tab, the comment list). Enter
    /// toggles the preview's column cursor, so the help popup reads this.
    pub fn focused_preview_selection_mode(&self) -> Option<bool> {
        let panel = match self.focused {
            _ if self.overview_active => return None,
            RightPaneFocus::Steps => self.steps.panels.get(self.steps.tabs.selected_index()),
            RightPaneFocus::Details => self.details.panels.get(self.details.tabs.selected_index()),
            RightPaneFocus::Comments => return None,
        };
        match panel {
            Some(crate::browser::TabContent::Preview(p)) => Some(p.in_selection_mode()),
            _ => None,
        }
    }

    /// Whether the side panel's comment list has focus: keys pick threads
    /// there, and `r` / `d` act on the picked one.
    pub fn rail_has_focus(&self) -> bool {
        self.side_comments.get()
            && self.focused == RightPaneFocus::Comments
            && self.comments_focus
            && self.rail_preview().is_some()
    }

    /// Route input over the side panel's comment list: keys pick and fold
    /// threads, the wheel scrolls the code (the list follows), a click picks
    /// the bubble under it. Returns whether the event was used.
    fn handle_rail_event(&mut self, event: &Event) -> bool {
        use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEventKind};
        if !self.side_comments.get() || self.rail_preview().is_none() {
            return false;
        }
        let rail_focused = self.rail_has_focus();
        // The frame's only tabs are the steps panel's, so `[` / `]` switch
        // those even from the list (focus leaves it if the list goes away).
        if rail_focused
            && let Event::Key(key) = event
            && matches!(key.code, KeyCode::Char('[' | ']'))
        {
            return self.steps.handle_event(event);
        }
        let area = self.last_rail_area.get();
        let Some(preview) = self.steps.get_step_preview_mut() else { return false };
        match event {
            Event::Key(key)
                if rail_focused
                    && (key.modifiers - ratatui::crossterm::event::KeyModifiers::SHIFT)
                        .is_empty() =>
            {
                preview.set_rail_focused(true);
                // A `/` search takes `n` / `N` here too; `}` / `{` (and
                // `j` / `k`) keep picking threads.
                let searching = preview.search_active();
                let handled = match key.code {
                    KeyCode::Char('n') if searching => preview.search_step(true),
                    KeyCode::Char('N') if searching => preview.search_step(false),
                    KeyCode::Down | KeyCode::Char('j' | 'n' | '}') => preview.pick_thread(true),
                    KeyCode::Up | KeyCode::Char('k' | 'N' | '{') => preview.pick_thread(false),
                    _ => preview.handle_rail_key(key.code),
                };
                tracing::debug!(target: "codemark::comments", key = ?key.code, handled, "side panel key");
                handled
            }
            Event::Mouse(mouse)
                if area.contains(ratatui::layout::Position::new(mouse.column, mouse.row)) =>
            {
                match mouse.kind {
                    MouseEventKind::ScrollDown => preview.scroll_by(1),
                    MouseEventKind::ScrollUp => preview.scroll_by(-1),
                    MouseEventKind::Down(MouseButton::Left) => {
                        preview.set_rail_focused(true);
                        preview.click_rail(mouse.row)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Render the details block with border, title offset, and content.
    fn render_details_block(&self, area: Rect, buf: &mut Buffer) {
        self.last_details_area.set(area);
        self.details.render(area, buf);
    }

    /// Render either the steps panel or, while a preview is resolving in the
    /// background, a loading indicator in its place.
    fn render_steps_or_loading(&self, area: Rect, buf: &mut Buffer) {
        if self.loading {
            self.render_loading_block(area, buf);
        } else {
            self.steps.render(area, buf);
        }
    }

    /// Render a bordered "Content" block with a centered animated spinner while a
    /// bookmark preview resolves on a background task.
    fn render_loading_block(&self, area: Rect, buf: &mut Buffer) {
        const SPINNER_FRAMES: &[&str] = &[
            "\u{28cb}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}",
            "\u{2827}", "\u{2807}", "\u{280f}",
        ];
        let frame = SPINNER_FRAMES[self.loading_tick % SPINNER_FRAMES.len()];

        // Stands in for the steps panel, so it borrows its focus state.
        let (focused, linked) =
            crate::browser::tabs::frame_focus(self.steps.focused, self.steps.linked);
        let border_color = crate::theme::palette().border(focused, linked);
        let border_style = Style::default().fg(border_color);
        let mut title = ratatui::text::Line::from(vec![
            ratatui::text::Span::raw("  "),
            ratatui::text::Span::styled("Content", Style::default().bold()),
        ]);
        // Reserve room on the right so the `[4]` badge can't overwrite the title
        // on a narrow pane (mirrors `TabbedPanel::render`).
        let health = self.preview_health();
        let reserved = crate::browser::tabs::top_border_reserved_width_full(4, false, health);
        let max_title_width = (area.width as usize).saturating_sub(reserved as usize + 1);
        title = crate::browser::tabs::truncate_line_to_width(title, max_title_width);
        let block = Block::bordered()
            .border_type(crate::browser::tabs::frame_border_type(focused))
            .title(title)
            .border_style(border_style);
        let inner = block.inner(area);
        block.render(area, buf);

        // Extend the top border line after the ╭ character (matching tabbed panels)
        for i in 1..=2u16 {
            let x = area.left() + i;
            let y = area.top();
            if x < area.right()
                && let Some(cell) = buf.cell_mut((x, y))
            {
                cell.set_char(crate::browser::tabs::frame_horizontal(focused));
                cell.set_style(border_style);
            }
        }

        // Match the steps panel's `[4]` badge while its preview is loading.
        crate::browser::tabs::render_pane_number_badge(area, buf, 4, border_style);

        // Draw the health label (knockout text) just left of the badge, matching
        // the steps panel.
        if let Some(h) = health {
            crate::browser::tabs::render_health_label(
                area,
                buf,
                h,
                crate::theme::palette().accent,
                4,
                false,
            );
        }

        let message = match &self.loading_label {
            Some(label) => format!("{frame}  Loading {label}…"),
            None => format!("{frame}  Loading preview…"),
        };
        let line = ratatui::text::Line::from(ratatui::text::Span::styled(
            message,
            Style::default().fg(crate::theme::palette().dim),
        ));
        let paragraph =
            ratatui::widgets::Paragraph::new(line).alignment(ratatui::layout::Alignment::Center);
        // Vertically center within the inner area.
        if inner.height > 0 {
            let y = inner.y + inner.height / 2;
            let row = Rect { x: inner.x, y, width: inner.width, height: 1 };
            paragraph.render(row, buf);
        }
    }

    /// Render the collection overview block with border, title offset, and content.
    ///
    /// Mirrors the steps tabbed panel's framing so the live collection overview
    /// occupies the same main area while browsing collections.
    fn render_overview_block(&self, area: Rect, buf: &mut Buffer) {
        // `self.focused` only names the right pane's *internal* focus (it stays
        // `Steps` while the collection list holds focus), so read the panel's
        // own focus. Unfocused, the overview still follows the list and scrolls
        // with `J`/`K`, so it's drawn as linked rather than dim.
        let (focused, linked) = crate::browser::tabs::frame_focus(self.overview.focused(), true);
        let border_color = crate::theme::palette().border(focused, linked);
        let border_style = Style::default().fg(border_color);

        let mut title = ratatui::text::Line::from(vec![
            ratatui::text::Span::raw("  "),
            ratatui::text::Span::styled("Overview", Style::default().bold()),
        ]);
        // Reserve room on the right so the `[4]` badge can't overwrite the title
        // on a narrow pane (mirrors `TabbedPanel::render`).
        let reserved =
            crate::browser::tabs::top_border_reserved_width_full(4, false, self.overview_health);
        let max_title_width = (area.width as usize).saturating_sub(reserved as usize + 1);
        title = crate::browser::tabs::truncate_line_to_width(title, max_title_width);
        let block = Block::bordered()
            .border_type(crate::browser::tabs::frame_border_type(focused))
            .title(title)
            .border_style(border_style);

        let inner = block.inner(area);
        block.render(area, buf);

        // Extend the top border line after the ╭ character (matching tabbed panels)
        for i in 1..=2u16 {
            let x = area.left() + i;
            let y = area.top();
            if x < area.right()
                && let Some(cell) = buf.cell_mut((x, y))
            {
                cell.set_char(crate::browser::tabs::frame_horizontal(focused));
                cell.set_style(border_style);
            }
        }

        // Match the steps panel's `[4]` badge while browsing a collection.
        crate::browser::tabs::render_pane_number_badge(area, buf, 4, border_style);

        // Draw the collection's health label (knockout text) just left of the
        // badge, matching the steps panel.
        if let Some(h) = self.overview_health {
            crate::browser::tabs::render_health_label(
                area,
                buf,
                h,
                crate::theme::palette().accent,
                4,
                false,
            );
        }

        self.overview.render(inner, buf);
    }

    /// Handle an event.
    pub fn handle_event(&mut self, event: &Event) -> bool {
        // The last frame may have hidden the list (e.g. the terminal narrowed
        // into the portrait layout), so move focus off it before routing:
        // otherwise this key would go to a pane that isn't drawn.
        self.leave_hidden_comments();
        let handled = self.route_event(event);
        // Beside the code the list is hidden with the Info and Query tabs: a
        // tab switch that hid it must not leave focus on it either.
        self.leave_hidden_comments();
        handled
    }

    /// Fall back to the preview (or overview) when the remembered section
    /// isn't drawn: an overview hides the details and the comment list, and
    /// the list also hides with the Info/Query tabs or a narrow layout. Used
    /// when focus returns to this pane, so it never lands on a hidden panel.
    pub fn ensure_visible_focus(&mut self) {
        if self.overview_active && self.focused != RightPaneFocus::Steps {
            tracing::debug!(
                target: "codemark::ui",
                section = ?self.focused,
                "section hidden by the overview; focusing the overview"
            );
            self.focus_steps();
        }
        self.leave_hidden_comments();
    }

    /// Whether this pane has a step pager to draw: an entered collection with
    /// more than one step. An expanded details pane can still hide it, which
    /// only the layout knows (see `BrowserLayout::arrows_page_steps`).
    pub fn has_step_pager(&self) -> bool {
        !self.overview_active && self.pager_total > 1
    }

    /// In an entered collection, page to the step holding bookmark `id` (a
    /// full id). Returns `false`, changing nothing, when no step on screen
    /// holds it.
    pub fn show_step_of(&mut self, id: &str) -> bool {
        if self.overview_active || self.active_tour_name.is_none() {
            return false;
        }
        let Some(step) = self.steps_data.iter().position(|s| s.bookmark.id == id) else {
            return false;
        };
        if step != self.pager_current {
            self.pager_current = step;
            self.needs_preview_update = true;
        }
        tracing::debug!(target: "codemark::ui", step, "paged to a linked step");
        true
    }

    /// Page one step forward or back, clamped to the collection's ends.
    pub fn page_step(&mut self, forward: bool) {
        if forward && self.pager_current + 1 < self.pager_total {
            self.pager_current += 1;
            self.needs_preview_update = true;
        } else if !forward && self.pager_current > 0 {
            self.pager_current -= 1;
            self.needs_preview_update = true;
        }
        tracing::debug!(
            target: "codemark::ui",
            step = self.pager_current,
            total = self.pager_total,
            forward,
            "paged collection steps"
        );
    }

    /// Move focus to the preview when the focused comment list isn't drawn.
    fn leave_hidden_comments(&mut self) {
        if self.focused == RightPaneFocus::Comments
            && (!self.side_comments.get() || self.rail_preview().is_none())
        {
            tracing::debug!(target: "codemark::ui", "comment list hidden; focusing the preview");
            self.focus_steps();
        }
    }

    /// [`Self::handle_event`] before the focus check.
    fn route_event(&mut self, event: &Event) -> bool {
        // Handle mouse clicks for internal focus switching
        if let Event::Mouse(mouse) = event
            && let ratatui::crossterm::event::MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left,
            ) = mouse.kind
        {
            let col = mouse.column;
            let row = mouse.row;

            let steps_area = self.steps.last_area();
            // Beside the code, one frame holds both: the list's column,
            // the frame's border rows included, is the list's; the rest is
            // the steps panel's.
            let rail = self.last_rail_area.get();
            if self.side_comments.get()
                && !rail.is_empty()
                && col >= rail.x
                && col < rail.right()
                // The border rows above and below the list are its own.
                && row + 1 >= rail.y
                && row <= rail.bottom()
            {
                self.focus_comments();
            } else if col >= steps_area.x
                && col < steps_area.x + steps_area.width
                && row >= steps_area.y
                && row < steps_area.y + steps_area.height
            {
                self.focus_steps();
            } else {
                let details_area = self.last_details_area.get();
                if col >= details_area.x
                    && col < details_area.x + details_area.width
                    && row >= details_area.y
                    && row < details_area.y + details_area.height
                {
                    self.focus_details();
                }
            }
        }

        if self.handle_rail_event(event) {
            return true;
        }

        // When the overview is shown, it takes the place of the steps panel in
        // the main area, so route "Steps"-bound events to the overview instead.
        let handled = match event {
            Event::Mouse(_) => {
                // For mouse events, check both to allow scrolling any hovered pane
                let main = if self.overview_active {
                    self.overview.handle_event(event)
                } else if self.loading {
                    // The loading screen stands in for the steps panel, whose
                    // stale content (an old Info tab's links) isn't drawn.
                    false
                } else {
                    self.steps.handle_event(event)
                };
                main || self.details.handle_event(event)
            }
            _ => {
                // For keyboard events, follow focus
                match self.focused {
                    RightPaneFocus::Steps if self.overview_active => {
                        self.overview.handle_event(event)
                    }
                    RightPaneFocus::Steps => self.steps.handle_event(event),
                    // Beside the code the pane holds only its Details tab,
                    // so `[` / `]` have nothing to switch to.
                    RightPaneFocus::Details
                        if self.side_comments.get()
                            && matches!(
                                event,
                                Event::Key(key) if matches!(
                                    key.code,
                                    ratatui::crossterm::event::KeyCode::Char('[' | ']')
                                )
                            ) =>
                    {
                        true
                    }
                    RightPaneFocus::Details => self.details.handle_event(event),
                    // The list's keys were handled above.
                    RightPaneFocus::Comments => false,
                }
            }
        };

        if handled {
            return true;
        }

        // Handle navigation within right pane if not handled by components
        if let Event::Key(key) = event {
            match key.code {
                // h/l page the steps from either section. The arrows page
                // them too, but the layout decides that (see
                // `BrowserLayout::arrows_page_steps`): it knows whether an
                // expanded details pane hides the pager.
                ratatui::crossterm::event::KeyCode::Char('h') => {
                    if self.pager_current > 0 {
                        self.pager_current = self.pager_current.saturating_sub(1);
                        self.needs_preview_update = true;
                    }
                    return true;
                }
                ratatui::crossterm::event::KeyCode::Char('l') => {
                    if self.pager_current + 1 < self.pager_total {
                        self.pager_current += 1;
                        self.needs_preview_update = true;
                    }
                    return true;
                }
                ratatui::crossterm::event::KeyCode::Down
                    if self.focused == RightPaneFocus::Steps =>
                {
                    self.focus_details();
                    return true;
                }
                ratatui::crossterm::event::KeyCode::Up
                    if self.focused == RightPaneFocus::Details =>
                {
                    self.focus_steps();
                    return true;
                }
                _ => {}
            }
        }

        false
    }

    /// Set focus state.
    pub fn set_focus(&mut self, focused: bool) {
        match self.focused {
            RightPaneFocus::Steps if self.overview_active => self.overview.set_focus(focused),
            RightPaneFocus::Steps => self.steps.set_focus(focused),
            RightPaneFocus::Details => self.details.set_focus(focused),
            RightPaneFocus::Comments => self.comments_focus = focused,
        }
    }

    /// Focus the steps section (or the overview when it occupies the main area).
    pub fn focus_steps(&mut self) {
        self.focused = RightPaneFocus::Steps;
        self.comments_focus = false;
        // Only the panel actually rendered in the main area should be focused.
        if self.overview_active {
            self.overview.set_focus(true);
            self.steps.set_focus(false);
        } else {
            self.steps.set_focus(true);
            self.overview.set_focus(false);
        }
        self.details.set_focus(false);
    }

    /// Focus the details section.
    pub fn focus_details(&mut self) {
        // The details pane is hidden while previewing a collection overview
        // (collections have no notes or comments), so keep focus on the
        // overview instead of landing on an invisible pane.
        if self.details_hidden() {
            self.focus_steps();
            return;
        }
        self.focused = RightPaneFocus::Details;
        self.comments_focus = false;
        self.details.set_focus(true);
        self.steps.set_focus(false);
        self.overview.set_focus(false);
    }

    /// Get the last rendered area.
    pub fn last_area(&self) -> Rect {
        self.last_area.get()
    }

    /// Invalidate every cached hit-test area, including the child panels.
    ///
    /// Called when the right pane isn't rendered (e.g. the left pane is
    /// fullscreen) so areas from the previous layout can't capture a click or
    /// scroll meant for a visible pane. `handle_event` routes mouse input
    /// through the steps/details/overview areas directly (not the outer
    /// `last_area`), so those must be cleared too or hidden preview content
    /// would still receive focus and scrolling.
    pub fn invalidate_areas(&self) {
        self.last_area.set(Rect::default());
        self.last_details_area.set(Rect::default());
        self.steps.invalidate_area();
        self.details.invalidate_area();
        self.overview.invalidate_area();
    }

    /// Scroll the main preview content by `delta` lines (positive scrolls down),
    /// regardless of focus. This drives the collection overview when one is
    /// active, otherwise the steps panel's active tab (code preview or info
    /// markdown). Returns true if the viewport moved.
    ///
    /// Lets `J`/`K` scroll the visible preview from anywhere in the browser
    /// without first focusing the right pane.
    pub fn scroll_main_content(&mut self, delta: i32) -> bool {
        if self.overview_active {
            self.overview.scroll_by(delta)
        } else {
            self.steps.scroll_active(delta)
        }
    }

    /// Cycle internal focus: Steps and Details, with the comment list
    /// between them while it is shown beside the code.
    pub fn cycle_internal_focus(&mut self, forward: bool) {
        let comments = self.side_comments.get() && self.rail_preview().is_some();
        match (self.focused, forward) {
            (RightPaneFocus::Steps, true) | (RightPaneFocus::Details, false) if comments => {
                self.focus_comments()
            }
            (RightPaneFocus::Comments, true) | (RightPaneFocus::Steps, false) => {
                self.focus_details()
            }
            (RightPaneFocus::Comments, false) => self.focus_steps(),
            (RightPaneFocus::Steps, _) => self.focus_details(),
            (RightPaneFocus::Details, _) => self.focus_steps(),
        }
    }

    /// Take the `codemark://` link last followed in any of this pane's
    /// markdown panels (the overview, the Info tab, Details or Comments), for
    /// the browser to navigate to. Only one panel has focus, so at most one
    /// holds a route.
    pub fn take_route(&mut self) -> Option<String> {
        let tabs = self.steps.panels.iter_mut().chain(self.details.panels.iter_mut());
        let mut markdown = tabs.filter_map(|panel| match panel {
            crate::browser::TabContent::Markdown(md) => Some(md),
            _ => None,
        });
        self.overview.take_route().or_else(|| markdown.find_map(MarkdownPanel::take_route))
    }

    /// Whether the currently visible main preview panel supports link
    /// navigation (`n`/`N`). Only markdown panels render links; the code preview
    /// (Steps) and query (Query) tabs do not, so the status bar and help popup
    /// hide the Links binding while one of those is active.
    pub fn link_navigation_available(&self) -> bool {
        // The live collection overview is markdown and renders its links.
        if self.overview_active {
            return true;
        }
        // The comment list beside the code holds bubbles, not markdown.
        if self.rail_has_focus() {
            return false;
        }
        match self.focused {
            // Both bottom tabs (Details/Comments) are markdown panels.
            RightPaneFocus::Details => matches!(
                self.details.panels.get(self.details.tabs.selected_index()),
                Some(crate::browser::TabContent::Markdown(_))
            ),
            // Among the steps tabs only the Info tab is markdown.
            RightPaneFocus::Steps => self.steps.get_markdown().is_some(),
            RightPaneFocus::Comments => false,
        }
    }

    /// Get the markdown content from the currently focused markdown panel.
    /// Returns the content from the Details panel when focused on Details,
    /// or from the Info tab's markdown panel when the Info tab is selected.
    /// Returns None if there's no content or the preview state is cleared.
    pub fn active_markdown_content(&self) -> Option<&str> {
        // When showing a live collection overview, the markdown is the overview
        // itself (there are no per-step bookmarks loaded).
        if self.overview_active {
            return Some(self.overview.markdown()).filter(|m| !m.trim().is_empty());
        }

        // Return None if there are no steps loaded (preview state is cleared)
        if self.steps_data.is_empty() {
            return None;
        }

        let content = match self.focused {
            RightPaneFocus::Details => {
                if let Some(crate::browser::TabContent::Markdown(md)) =
                    self.details.panels.get(self.details.tabs.selected_index())
                {
                    Some(md.markdown())
                } else {
                    None
                }
            }
            RightPaneFocus::Comments => None,
            RightPaneFocus::Steps => {
                // Only return markdown if the Info tab is selected
                if self.steps.tabs.selected_index() == INFO_TAB_INDEX {
                    self.steps.get_markdown().map(|m| m.markdown())
                } else {
                    None
                }
            }
        };

        // Filter out empty or whitespace-only content
        content.filter(|m| !m.trim().is_empty())
    }
}

/// What the code pane shows for a step whose file is only on `branch`, which
/// no worktree has checked out.
fn not_checked_out_message(file: &str, branch: &str) -> String {
    format!(
        "{file} is not in this checkout.\n\n\
         It is on branch `{branch}`, which no worktree has checked out.\n\
         Check the branch out in a worktree to view this step:\n\n    \
         git worktree add <path> {branch}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use codemark_core::engine::bookmark::{BookmarkHealth, Visibility};
    use tempfile::TempDir;

    fn sample_bookmark(id: &str, query: &str, file_path: &str) -> Bookmark {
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

    fn sample_collection(id: &str, name: &str) -> codemark_core::engine::bookmark::Collection {
        codemark_core::engine::bookmark::Collection {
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

    /// A refresh reloads Details from the top; `restore_reading` puts back
    /// the saved scroll when it shows the same text again, not otherwise.
    #[test]
    fn restore_reading_keeps_the_scroll_of_unchanged_panels() {
        let (mut pane, _db, _tmp) = right_pane_with_collection();
        let long: String = (0..50).map(|i| format!("line {i}\n\n")).collect();
        pane.set_details_and_comments(long.clone(), "comments".into());
        let details = |pane: &mut RightPane| {
            pane.details_markdown_mut(DETAILS_TAB_INDEX).unwrap().scroll_offset()
        };
        assert!(pane.details_markdown_mut(DETAILS_TAB_INDEX).unwrap().scroll_by(7));
        let saved = pane.active_snapshot().reading();

        pane.set_details_and_comments(long.clone(), "comments".into());
        assert_eq!(details(&mut pane), 0, "a reload starts at the top");
        pane.restore_reading(saved.clone());
        assert_eq!(details(&mut pane), 7, "same text: the scroll comes back");

        pane.set_details_and_comments(format!("{long}more\n"), "comments".into());
        pane.restore_reading(saved);
        assert_eq!(details(&mut pane), 0, "other text starts at the top");
    }

    /// Build a `RightPane` over a temp database seeded with a two-step collection.
    fn right_pane_with_collection() -> (RightPane, Database, TempDir) {
        let tmp = TempDir::new().expect("tempdir");
        let db_path = tmp.path().join("repo").join(".codemark").join("codemark.db");
        let db = Database::create(&db_path).expect("create db");
        db.insert_bookmark(&sample_bookmark("bm-1", "fn main", "src/main.rs")).unwrap();
        db.insert_bookmark(&sample_bookmark("bm-2", "struct Config", "src/config.rs")).unwrap();
        db.insert_collection(&sample_collection("col-1", "Tour")).unwrap();
        db.add_to_collection("col-1", &["bm-1".to_string(), "bm-2".to_string()]).unwrap();
        let pane = RightPane::new(&db);
        (pane, db, tmp)
    }

    #[test]
    fn hiding_details_clears_its_hit_test_caches() {
        let (mut pane, db, _tmp) = right_pane_with_collection();
        pane.load_tour(&db, "Tour");

        let area = Rect::new(0, 0, 80, 40);

        // With details visible, render records both the details area and the
        // details TabbedPanel's own hit-test area.
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, RightPaneSize::Regular, DetailsPaneSize::Regular);
        assert!(
            !pane.last_details_area.get().is_empty(),
            "details area should be recorded when the details block is drawn",
        );
        assert!(
            !pane.details.last_area().is_empty(),
            "details panel area should be recorded when the details block is drawn",
        );

        // Hiding details (e.g. fullscreen preview) skips the details block, so
        // both caches must be cleared or a click/scroll would still reach the
        // now-hidden Details panel through the stale areas.
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, RightPaneSize::PreviewOnly, DetailsPaneSize::Regular);
        assert!(
            pane.last_details_area.get().is_empty(),
            "hidden details must clear last_details_area",
        );
        assert!(
            pane.details.last_area().is_empty(),
            "hidden details must clear the details panel's hit-test area",
        );
    }

    #[test]
    fn expanded_details_clears_the_steps_hit_test_cache() {
        let (mut pane, db, _tmp) = right_pane_with_collection();
        pane.load_tour(&db, "Tour");

        let area = Rect::new(0, 0, 80, 40);

        // A normal render draws the Steps panel and records its hit-test area.
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, RightPaneSize::Regular, DetailsPaneSize::Regular);
        assert!(
            !pane.steps.last_area().is_empty(),
            "steps area should be recorded when the steps panel is drawn",
        );

        // Expanding Details takes over the full pane (steps hidden), so the Steps
        // area must be cleared or a click/scroll would still reach the now-hidden
        // Steps panel through its stale rectangle.
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, RightPaneSize::Regular, DetailsPaneSize::Half);
        assert!(
            pane.steps.last_area().is_empty(),
            "expanded details must clear the steps panel's hit-test area",
        );
    }

    #[test]
    fn paging_targets_the_new_step_for_inline_code_and_background_markdown() {
        let (mut pane, db, _tmp) = right_pane_with_collection();
        pane.load_tour(&db, "Tour");
        assert_eq!(pane.pager_total, 2);
        assert_eq!(pane.current_step_bookmark_id(), Some("bm-1"));
        assert_eq!(pane.current_step_render_input().map(|(bm, _)| bm.id), Some("bm-1".to_string()));

        // Simulate a pager move to the second step (as `RightPane::handle_event`
        // does) and refresh the inline code pane.
        pane.pager_current = 1;
        pane.update_step_code();

        // Both the staleness key and the background-render snapshot now point at
        // the second step: a late result for bm-1 is dropped, and the spawned
        // task renders bm-2's markdown.
        assert_eq!(pane.current_step_bookmark_id(), Some("bm-2"));
        assert_eq!(pane.current_step_render_input().map(|(bm, _)| bm.id), Some("bm-2".to_string()));
    }

    #[test]
    fn reloading_a_tour_reopens_on_the_requested_step() {
        // The live loader renders the step's markdown on a background task.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let (mut pane, db, _tmp) = right_pane_with_collection();
        let mut cache = HashMap::new();
        pane.load_tour_live_at(&db, "Tour", &mut cache, 1);
        assert_eq!(pane.pager_current, 1);
        assert_eq!(pane.current_step_bookmark_id(), Some("bm-2"));
        // Out of range (steps removed while unfocused): the last step.
        pane.load_tour_live_at(&db, "Tour", &mut cache, 9);
        assert_eq!(pane.current_step_bookmark_id(), Some("bm-2"));
        pane.load_tour_live(&db, "Tour", &mut cache);
        assert_eq!(pane.current_step_bookmark_id(), Some("bm-1"));
    }

    #[test]
    fn refreshing_the_same_step_keeps_the_preview_cursor() {
        use crate::component::Component;
        let (mut pane, db, tmp) = right_pane_with_collection();
        pane.load_tour(&db, "Tour");
        let file = tmp.path().join("main.rs");
        std::fs::write(&file, "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\n").unwrap();
        pane.steps_data[0].file_path = file.to_string_lossy().into_owned();
        pane.steps_data[0].line_number = 0;
        pane.steps_data[0].line_end = Some(0);
        pane.steps_data[0].resolved = true;
        pane.update_step_code();

        // The user moves the cursor (keyboard or a click on a comment).
        let preview = pane.steps.get_step_preview_mut().unwrap();
        preview.set_focus(true);
        for _ in 0..2 {
            preview.handle_event(&Event::Key(ratatui::crossterm::event::KeyEvent::from(
                ratatui::crossterm::event::KeyCode::Char('j'),
            )));
        }
        assert_eq!(preview.cursor_position(), Some((2, None)));

        // A refresh of the same step (e.g. the rebuild on FocusGained) keeps it.
        pane.update_step_code();
        let preview = pane.steps.get_step_preview_mut().unwrap();
        assert_eq!(preview.cursor_position(), Some((2, None)), "refresh must not reset the cursor");

        // The range changes on the same code after the user moved (a live
        // resolution landing after a placeholder): the highlight follows, the
        // cursor stays where the user put it.
        pane.steps_data[0].line_number = 3;
        pane.steps_data[0].line_end = Some(3);
        pane.update_step_code();
        let preview = pane.steps.get_step_preview_mut().unwrap();
        assert_eq!(preview.cursor_position(), Some((2, None)), "the user's cursor stays");

        // Without a user move since, a new range places the cursor on it.
        preview.jump_to_range(0, Some(0));
        pane.steps_data[0].line_number = 1;
        pane.steps_data[0].line_end = Some(1);
        pane.update_step_code();
        let preview = pane.steps.get_step_preview_mut().unwrap();
        assert_eq!(preview.cursor_position(), Some((1, None)));
    }

    #[test]
    fn a_live_range_after_a_placeholder_keeps_a_click_made_in_between() {
        use crate::component::Component;
        let (mut pane, db, tmp) = right_pane_with_collection();
        pane.load_tour(&db, "Tour");
        let file = tmp.path().join("main.rs");
        let code: String = (0..30).map(|i| format!("fn f{i}() {{}}\n")).collect();
        std::fs::write(&file, code).unwrap();
        // Paging shows a step from persisted data first: no range yet.
        pane.steps_data[0].file_path = file.to_string_lossy().into_owned();
        pane.steps_data[0].line_number = 20;
        pane.steps_data[0].line_end = Some(22);
        pane.steps_data[0].resolved = false;
        pane.update_step_code();

        // The user clicks a line before the live resolution lands.
        let preview = pane.steps.get_step_preview_mut().unwrap();
        preview.set_focus(true);
        preview.handle_event(&Event::Key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Char('j'),
        )));
        assert_eq!(preview.cursor_position(), Some((0, None)));

        // The live range arrives: highlighted, but the cursor is not moved.
        pane.steps_data[0].resolved = true;
        pane.update_step_code();
        let preview = pane.steps.get_step_preview_mut().unwrap();
        assert_eq!(preview.cursor_position(), Some((0, None)));
        let buf = {
            let area = ratatui::layout::Rect::new(0, 0, 40, 40);
            let mut buf = ratatui::buffer::Buffer::empty(area);
            preview.render(area, &mut buf);
            buf
        };
        let marked = |y: u16| buf[(0, y)].symbol() == "┃";
        // Row 0 is the file header; line n is on row n + 1.
        assert!(marked(21) && marked(23) && !marked(20), "range 20-22 is highlighted");
    }

    #[test]
    fn apply_step_markdown_updates_the_info_tab() {
        let (mut pane, db, _tmp) = right_pane_with_collection();
        pane.load_tour(&db, "Tour");

        pane.apply_step_markdown(crate::browser::StepPreviewMarkdown {
            info_markdown: "# INFO-MARKER".to_string(),
            details_markdown: "DETAILS-MARKER".to_string(),
            comments_markdown: "COMMENTS-MARKER".to_string(),
        });

        // `get_markdown` only returns the Info panel when its tab is active
        // (it defaults to the Steps/code tab), so select Info before reading.
        pane.steps.tabs.set_selected(INFO_TAB_INDEX);
        let info = pane.steps.get_markdown().map(|m| m.markdown().to_string()).unwrap_or_default();
        assert!(info.contains("INFO-MARKER"), "info tab should show applied markdown, got: {info}");
    }

    #[test]
    fn clicks_on_the_loading_screen_skip_the_hidden_info_links() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut pane, db, _tmp) = right_pane_with_collection();
        pane.load_tour(&db, "Tour");
        pane.steps.tabs.set_selected(INFO_TAB_INDEX);
        pane.apply_step_markdown(crate::browser::StepPreviewMarkdown {
            info_markdown: "[old](codemark://bookmark/stale)".to_string(),
            details_markdown: String::new(),
            comments_markdown: String::new(),
        });
        let area = Rect::new(0, 0, 80, 30);
        pane.render(
            area,
            &mut Buffer::empty(area),
            RightPaneSize::Regular,
            DetailsPaneSize::Regular,
        );
        let info = pane.steps.get_markdown().expect("info tab").last_area();
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: info.x,
            row: info.y,
            modifiers: KeyModifiers::NONE,
        });

        pane.begin_loading(None);
        pane.render(
            area,
            &mut Buffer::empty(area),
            RightPaneSize::Regular,
            DetailsPaneSize::Regular,
        );
        pane.handle_event(&click);
        assert_eq!(pane.take_route(), None, "the loading screen hides the Info links");

        pane.finish_loading();
        pane.render(
            area,
            &mut Buffer::empty(area),
            RightPaneSize::Regular,
            DetailsPaneSize::Regular,
        );
        pane.handle_event(&click);
        assert_eq!(pane.take_route().as_deref(), Some("codemark://bookmark/stale"));
    }

    #[test]
    fn synchronous_render_supersedes_an_in_flight_background_render() {
        let (mut pane, db, _tmp) = right_pane_with_collection();
        pane.load_tour(&db, "Tour");

        // A background render captures the current request id.
        let in_flight = pane.next_step_preview_request();

        // A synchronous re-render of the same step — e.g. a `FocusGained` reload
        // projecting against a fresh HEAD — must supersede that in-flight render
        // so its (older) result is dropped instead of clobbering fresh markdown.
        pane.update_preview(&db);

        assert!(
            pane.step_preview_request() > in_flight,
            "a synchronous render must advance the request id past an in-flight background render"
        );
    }

    #[test]
    fn refresh_overview_health_re_anchors_after_a_pull_replaces_the_collection() {
        let (mut pane, db, _tmp) = right_pane_with_collection();

        pane.load_collection_overview(&db, "col-1");
        pane.overview_health = Some(crate::component::HealthStatus::Broken);

        // Mimic a pull: the re-import deletes the row the overview captured and
        // recreates the collection under a fresh id carrying the same name.
        //
        // A distinct (file_path, query) so `insert_bookmark`'s dedupe returns this
        // fresh id rather than reusing bm-1's row.
        db.insert_bookmark(&sample_bookmark("bm-3", "fn pulled", "src/pulled.rs")).unwrap();
        // Collection health is derived from each member's current resolution, so
        // the replacement needs a resolved bookmark to report Active.
        db.insert_resolution(&codemark_core::engine::bookmark::Resolution {
            id: "res-3".to_string(),
            bookmark_id: "bm-3".to_string(),
            resolved_at: "2026-01-01T00:00:00Z".to_string(),
            health: BookmarkHealth::Active,
            commit_hash: None,
            method: codemark_core::engine::bookmark::ResolutionMethod::Exact,
            match_count: Some(1),
            file_path: Some("src/pulled.rs".to_string()),
            byte_range: None,
            line_range: None,
            content_hash: None,
            headline: None,
            snapshot: None,
            breadcrumbs: None,
            is_dirty: false,
        })
        .unwrap();
        db.delete_collection_by_id("col-1").unwrap();
        db.insert_collection(&sample_collection("col-2", "Tour")).unwrap();
        db.add_to_collection("col-2", &["bm-3".to_string()]).unwrap();

        pane.refresh_overview_health(&db);

        // The label must track the replacement rather than freezing at the
        // pre-pull value, and the pane must now be anchored to the new id.
        assert_eq!(pane.active_collection_id.as_deref(), Some("col-2"));
        assert_eq!(pane.overview_health, Some(crate::component::HealthStatus::Healthy));
    }

    /// The overview's top-left border cell color after rendering `pane`.
    fn overview_border_color(pane: &RightPane) -> ratatui::style::Color {
        let area = Rect::new(0, 0, 60, 20);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, RightPaneSize::default(), DetailsPaneSize::default());
        buf[(0, 0)].fg
    }

    #[test]
    fn overview_border_is_linked_not_focused_while_the_list_holds_focus() {
        let (mut pane, db, _tmp) = right_pane_with_collection();
        pane.load_collection_overview(&db, "col-1");
        let palette = crate::theme::palette();

        // The right pane's internal focus stays on Steps while the collection
        // list is focused: the overview must not draw as focused then.
        pane.set_focus(false);
        assert_eq!(pane.focused, RightPaneFocus::Steps);
        assert_eq!(
            overview_border_color(&pane),
            palette.linked(),
            "linked while the list is focused"
        );

        pane.set_focus(true);
        assert_eq!(overview_border_color(&pane), palette.accent, "accent once focused");
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A repo whose main checkout is on `main`, a `feature` branch, and a
    /// database holding one collection made on `feature` whose only step is
    /// `src/only_on_feature.dart`, a file the main checkout doesn't have.
    fn repo_with_feature_collection(language: &str) -> (Database, TempDir, std::path::PathBuf) {
        let tmp = TempDir::new().expect("tempdir");
        let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir_all(root.join(".codemark")).unwrap();
        std::fs::write(root.join(".gitignore"), ".codemark/\n").unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        git(&root, &["branch", "feature"]);

        let db = Database::create(&root.join(".codemark").join("codemark.db")).unwrap();
        let mut bm =
            sample_bookmark("bm-1", "(function_signature) @target", "src/only_on_feature.dart");
        bm.language = language.to_string();
        db.insert_bookmark(&bm).unwrap();
        let mut col = sample_collection("col-1", "Tour");
        col.created_branch = Some("feature".to_string());
        db.insert_collection(&col).unwrap();
        db.add_to_collection("col-1", &["bm-1".to_string()]).unwrap();
        (db, tmp, root)
    }

    /// With `feature` checked out in a worktree, the collection reads from it
    /// as if it were the current checkout: the step's file (shown and opened
    /// in an editor) is the worktree's, and nothing is dimmed.
    #[test]
    fn a_collection_reads_from_the_worktree_its_branch_is_checked_out_in() {
        let (db, _tmp, root) = repo_with_feature_collection("dart");
        let wt = root.with_file_name("wt");
        git(&root, &["worktree", "add", "-q", wt.to_str().unwrap(), "feature"]);
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(wt.join("src/only_on_feature.dart"), "int f() => 1;\n").unwrap();

        let mut pane = RightPane::new(&db);
        pane.load_tour(&db, "Tour");

        assert_eq!(pane.active_checkout.worktree_root(), Some(wt.as_path()));
        let step = &pane.steps_data[0];
        assert_eq!(std::path::Path::new(&step.file_path), wt.join("src/only_on_feature.dart"));
        assert_ne!(step.health, crate::component::HealthStatus::NotCheckedOut);
        let code = pane.steps.get_step_preview_mut().map(|p| p.code().to_string());
        assert_eq!(code.as_deref(), Some("int f() => 1;\n"));
    }

    /// With no worktree on `feature`, a step whose file main doesn't have is
    /// reported as not checked out, and the code pane says why. That outranks
    /// a missing grammar (the language here has none): installing it wouldn't
    /// make the file readable.
    #[test]
    fn a_step_only_on_a_branch_without_a_worktree_says_it_is_not_checked_out() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let (db, _tmp, _root) = repo_with_feature_collection("no-such-language");

        let mut pane = RightPane::new(&db);
        let mut cache = HashMap::new();
        pane.load_tour_live(&db, "Tour", &mut cache);

        assert_eq!(pane.active_checkout.branch(), Some("feature"));
        assert_eq!(pane.steps_data[0].health, crate::component::HealthStatus::NotCheckedOut);
        let code = pane.steps.get_step_preview_mut().map(|p| p.code().to_string()).unwrap();
        assert!(code.contains("on branch `feature`, which no worktree has checked out"), "{code}");
    }
}
