use crate::browser::{
    ContentTab, ContentTabOrder, ContextTab, FiltersTab, Tab, TabContent, TabSelection,
    tabs::BORDER_EXTENSION,
};
use crate::component::{CodePreview, HealthStatus, MarkdownPanel, Panel, PanelItem};
use crate::event::Event;
use codemark_core::engine::bookmark::{Bookmark, BookmarkFilter, BookmarkHealth};
use codemark_core::engine::projection;
use codemark_core::git::forge::ForgeKind;
use codemark_core::parser::languages::Language;
use codemark_core::query::classifier::get_node_icon;
use codemark_core::query::summarizer;
use codemark_core::storage::db::Database;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::Widget,
};

/// A tabbed panel component with multiple content panels.
pub struct TabbedPanel {
    /// Tab selection
    pub tabs: TabSelection,
    /// Content panels for each tab
    pub panels: Vec<TabContent>,
    /// Currently focused
    pub focused: bool,
    /// Last rendered area
    pub last_area: std::cell::Cell<Rect>,
    /// Pending selection change (bookmark ID) to be retrieved after event handling
    pub pending_selection_change: std::cell::Cell<Option<String>>,
    /// Set when the active tab changed during the last `handle_event`. Filters
    /// are pane-scoped (one query per pane, applied to the active tab), so the
    /// owning layout drains this to clear the pane's stored filter on a tab
    /// switch instead of carrying it over to the newly active tab.
    pub tab_changed: std::cell::Cell<bool>,
    /// Set when a click on the top-border sort glyph cycled the active list's
    /// sort during the last `handle_event`. The owning layout drains this to
    /// refresh the preview, mirroring the `S` keyboard shortcut.
    pub sort_changed: std::cell::Cell<bool>,
    /// Number-key shortcut that jumps focus to this pane, rendered as a `[N]`
    /// badge on the top border. `None` hides the badge (e.g. in tests).
    pub pane_number: Option<u8>,
    /// Optional health label drawn as knockout text on the top border, just left
    /// of the sort-icon/pane-number badge. Set by the owning pane before render
    /// so the preview's health is spelled out alongside the colored dots. `None`
    /// hides the label (all panels except the preview/steps panel).
    pub health_label: std::cell::Cell<Option<HealthStatus>>,
    /// Whether this panel follows another pane's selection (the main preview,
    /// which `J`/`K` scroll from any pane). Unfocused, its border is drawn in
    /// the "linked" color instead of dim so it reads as semi-active.
    pub linked: bool,
}

/// Convert a bookmark to a PanelItem with consistent formatting.
///
/// This function encapsulates the common logic for displaying bookmarks
/// in the TUI, ensuring consistent formatting across all contexts.
///
/// # Arguments
/// * `bookmark` - The bookmark to convert
/// * `db` - Database reference for fetching health status
/// * `use_full_summary` - If true, use the full summary format (label + identifier).
///   If false, use only the identifier for more compact display.
///
/// # Returns
/// A PanelItem with formatted display text, health status, icon, and metadata
/// Compute the [`HealthStatus`] for a bookmark, using live projection against
/// the current HEAD when a resolution is available and falling back to the
/// bookmark's persisted health otherwise.
///
/// This is the single source of truth for the health dot shown across the TUI
/// (bookmarks panel, collection pager), so those indicators stay consistent.
/// Map a persisted [`BookmarkHealth`] to a UI [`HealthStatus`] without any git
/// projection or database read. Cheap enough to call per step during a
/// synchronous list/collection build; live projection (which touches git) is
/// layered on top asynchronously via [`bookmark_health`].
pub fn persisted_bookmark_health(health: BookmarkHealth) -> HealthStatus {
    match health {
        BookmarkHealth::Active => HealthStatus::Healthy,
        BookmarkHealth::Drifted => HealthStatus::Drifted,
        BookmarkHealth::Stale | BookmarkHealth::Archived => HealthStatus::Broken,
    }
}

pub fn bookmark_health(
    bookmark: &Bookmark,
    db: &Database,
    current_head: Option<&str>,
) -> HealthStatus {
    let Some(ref resolution_id) = bookmark.current_resolution_id else {
        return persisted_bookmark_health(bookmark.health);
    };

    match db.get_resolution(resolution_id) {
        Ok(Some(resolution)) => {
            match projection::project_resolution_status(
                &resolution,
                bookmark,
                current_head,
                db.path(),
            ) {
                Ok(ui_status) => HealthStatus::from(ui_status),
                Err(_) => persisted_bookmark_health(resolution.health),
            }
        }
        _ => persisted_bookmark_health(bookmark.health),
    }
}

pub fn bookmark_to_panel_item(
    bookmark: &Bookmark,
    db: &Database,
    use_full_summary: bool,
    current_head: Option<&str>,
) -> PanelItem {
    let health = bookmark_health(bookmark, db, current_head);

    // Try to get a summary from the query for better display
    let summary_info = bookmark
        .language
        .parse::<Language>()
        .ok()
        .and_then(|lang| summarizer::summarize_query(&bookmark.query, Some(lang)).ok());

    let summary = if use_full_summary {
        summary_info.as_ref().and_then(|s| s.format()).unwrap_or_else(|| bookmark.query.clone())
    } else {
        summary_info.as_ref().map(|s| s.short_display()).unwrap_or_else(|| bookmark.query.clone())
    };

    let icon = summary_info.as_ref().map(|s| get_node_icon(&s.label)).unwrap_or("");

    // Keep the full path; it is compressed to the available pane width at render
    // time so it grows/shrinks as the left-pane layout is cycled.
    let mut item = PanelItem::new(&bookmark.file_path)
        .compressible_path()
        .metadata(bookmark.created_by.clone().unwrap_or_default())
        .health(health)
        .icon(icon)
        .created_at(bookmark.created_at.clone())
        .user_data(bookmark.id.clone());

    if !summary.is_empty() {
        item = item.emphasis(summary);
    }

    item
}

/// Create a `PanelItem` from a bookmark, seeding its health dot from the cached
/// *live* status when one has already been resolved (else `Unknown`).
///
/// Used when building panels whose health dots are updated asynchronously via
/// `LiveHealthBatch` events. Seeding from the cache means a rebuild (e.g. a
/// tag/branch filter) shows the resolved dot immediately instead of flashing
/// grey, while still avoiding the per-bookmark DB + git ancestry queries that
/// `bookmark_to_panel_item` performs.
fn bookmark_to_panel_item_cached(
    bookmark: &Bookmark,
    live: &std::collections::HashMap<String, HealthStatus>,
    repo_root: Option<&str>,
) -> PanelItem {
    let summary_info = bookmark
        .language
        .parse::<Language>()
        .ok()
        .and_then(|lang| summarizer::summarize_query(&bookmark.query, Some(lang)).ok());

    let summary =
        summary_info.as_ref().map(|s| s.short_display()).unwrap_or_else(|| bookmark.query.clone());

    let icon = summary_info.as_ref().map(|s| get_node_icon(&s.label)).unwrap_or("");

    let health = live
        .get(&super::health_key(repo_root, &bookmark.id))
        .copied()
        .unwrap_or(HealthStatus::Unknown);
    let mut item = PanelItem::new(&bookmark.file_path)
        .compressible_path()
        .metadata(bookmark.created_by.clone().unwrap_or_default())
        .health(health)
        .icon(icon)
        .created_at(bookmark.created_at.clone())
        .user_data(bookmark.id.clone());

    if !summary.is_empty() {
        item = item.emphasis(summary);
    }

    item
}

/// Collection membership counts for one repo's bookmarks (see
/// [`Database::membership_counts`]), or `None` when the lookup fails so the
/// caller marks no row rather than every row as an orphan.
pub(crate) fn membership_counts_or_log(
    db: &Database,
) -> Option<std::collections::HashMap<String, usize>> {
    db.membership_counts()
        .inspect_err(|e| {
            tracing::warn!(target: "codemark::db", error = %e, "failed to load collection membership counts");
        })
        .ok()
}

/// Tag a bookmark row as an orphan when `membership` (from
/// [`membership_counts_or_log`]) has no entry for it. Every builder of
/// Bookmarks rows (full list, tag-filtered list, search results) goes through
/// this so the tag survives narrowing the list.
pub(crate) fn mark_orphan(
    item: PanelItem,
    membership: Option<&std::collections::HashMap<String, usize>>,
    bookmark_id: &str,
) -> PanelItem {
    let orphan = membership.is_some_and(|counts| !counts.contains_key(bookmark_id));
    item.orphan(orphan)
}

/// Display name for a repo root: its last path component (e.g.
/// `/home/u/codemark` -> `codemark`), falling back to the full string.
pub(crate) fn repo_display_name(root: &std::path::Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| root.to_string_lossy().to_string())
}

/// Build merged collection + bookmark rows across the given repos.
///
/// `multi` (derived from the repo count) controls whether the repo name is
/// surfaced on each row: for bookmarks the author (metadata) is replaced with
/// the repo name, and for collections the branch (secondary_text) is replaced
/// with the repo name. With a single repo, rows are byte-for-byte identical to
/// [`TabbedPanel::build_content_items`] output (parity) — the only added state
/// is the repo tag, which does not affect rendering.
///
/// When multi, rows are interleaved across repos by `created_at` descending so
/// the most recent items surface first; single-repo order is preserved exactly.
pub fn build_merged_content<'a>(
    repos: impl Iterator<Item = (&'a std::path::Path, &'a Database)>,
    live: &std::collections::HashMap<String, HealthStatus>,
    bookmark_live: &std::collections::HashMap<String, HealthStatus>,
) -> (Vec<PanelItem>, Vec<PanelItem>) {
    let repos: Vec<(&std::path::Path, &Database)> = repos.collect();
    let multi = repos.len() > 1;

    let mut collections: Vec<PanelItem> = Vec::new();
    let mut bookmarks: Vec<PanelItem> = Vec::new();

    for (root, db) in repos {
        let name = repo_display_name(root);
        let root_key = root.to_string_lossy();

        // Key the live-health lookups by this repo's root so a shared id across
        // repos reads each repo's own cached dot.
        let (_tours, repo_collections, repo_bookmarks) =
            TabbedPanel::build_content_items(db, live, bookmark_live, Some(&root_key));

        for mut item in repo_collections {
            item = item.repo(name.clone(), root_key.clone());
            // Multi-repo replaces the branch with the bare repo name.
            if multi {
                item.set_secondary_text(name.clone());
            }
            collections.push(item);
        }

        for mut item in repo_bookmarks {
            item = item.repo(name.clone(), root_key.clone());
            // Multi-repo replaces the author with the bare repo name.
            if multi {
                item.set_metadata(name.clone());
            }
            bookmarks.push(item);
        }
    }

    // Interleave by recency only in multi mode; single-repo output must keep the
    // db's native order to stay identical to `build_content_items`.
    if multi {
        collections.sort_by(|a, b| b.created_at_str().cmp(&a.created_at_str()));
        bookmarks.sort_by(|a, b| b.created_at_str().cmp(&a.created_at_str()));
    }

    (collections, bookmarks)
}

impl TabbedPanel {
    /// Get the step preview.
    pub fn get_step_preview(&self) -> Option<&CodePreview> {
        match self.panels.first() {
            Some(TabContent::Preview(p)) => Some(p),
            _ => None,
        }
    }

    /// Get the step preview for modification.
    pub fn get_step_preview_mut(&mut self) -> Option<&mut CodePreview> {
        match self.panels.get_mut(0) {
            Some(TabContent::Preview(p)) => Some(p),
            _ => None,
        }
    }

    /// Get the query preview for modification.
    pub fn get_query_preview_mut(&mut self) -> Option<&mut CodePreview> {
        match self.panels.get_mut(2) {
            Some(TabContent::Preview(p)) => Some(p),
            _ => None,
        }
    }

    /// Scroll the active tab's content by `delta` lines (positive scrolls down),
    /// regardless of focus. Returns true if the viewport moved. Only the
    /// scrollable content kinds (code preview, markdown) respond; list tabs are
    /// driven by selection, not a free viewport, so they ignore this.
    pub fn scroll_active(&mut self, delta: i32) -> bool {
        match self.panels.get_mut(self.tabs.selected_index()) {
            Some(TabContent::Preview(p)) => p.scroll_by(delta),
            Some(TabContent::Markdown(p)) => p.scroll_by(delta),
            _ => false,
        }
    }

    /// Re-apply the current default syntax theme to every code preview held by
    /// this panel, re-highlighting their cached content.
    ///
    /// Previews capture their theme at construction, so a runtime theme change
    /// (via the Settings overlay) must push the new theme into existing
    /// previews — otherwise the chrome re-themes while the code stays stale.
    pub fn reapply_preview_theme(&mut self) {
        let theme = crate::component::code_preview::current_default_theme();
        for panel in &mut self.panels {
            if let TabContent::Preview(preview) = panel {
                preview.set_theme(theme.clone());
            }
        }
    }

    /// Get the currently active markdown panel for modification.
    pub fn get_markdown_mut(&mut self) -> Option<&mut MarkdownPanel> {
        for panel in &mut self.panels {
            if let TabContent::Markdown(p) = panel {
                return Some(p);
            }
        }
        None
    }

    /// Get the currently active markdown panel (immutable).
    /// Returns the markdown panel only if the active tab contains markdown content.
    pub fn get_markdown(&self) -> Option<&MarkdownPanel> {
        match self.panels.get(self.tabs.selected_index()) {
            Some(TabContent::Markdown(p)) => Some(p),
            _ => None,
        }
    }

    /// Get the currently active panel (immutable).
    pub fn active_panel(&self) -> Option<&Panel> {
        let active_index = self.tabs.selected_index();
        match self.panels.get(active_index) {
            Some(TabContent::List(p)) => Some(p),
            _ => None,
        }
    }

    /// The active tab's list sort method, if that tab is a list with sorting
    /// enabled. Drives the sort glyph on the top border.
    pub fn active_sort_method(&self) -> Option<crate::component::SortMethod> {
        self.active_panel().and_then(|p| p.sort_method())
    }

    /// Get the currently active panel for modification.
    pub fn active_panel_mut(&mut self) -> Option<&mut Panel> {
        let active_index = self.tabs.selected_index();
        match self.panels.get_mut(active_index) {
            Some(TabContent::List(p)) => Some(p),
            _ => None,
        }
    }

    /// Get a specific list panel by index for modification.
    pub fn get_list_panel_mut(&mut self, index: usize) -> Option<&mut Panel> {
        match self.panels.get_mut(index) {
            Some(TabContent::List(p)) => Some(p),
            _ => None,
        }
    }

    /// Build the list of repository items.
    pub fn build_repo_items(db: &Database, registry: &rusqlite::Connection) -> Vec<PanelItem> {
        use codemark_core::storage::registry;
        if let Ok(repos) = registry::list_repos(registry) {
            let active_root = db
                .path()
                .parent() // .codemark/
                .and_then(|p| p.parent()) // repo_root/
                .map(|p| p.to_path_buf())
                .unwrap_or_default();

            repos
                .into_iter()
                .map(|repo| {
                    let is_active = repo.repo_root == active_root;
                    let forge = repo
                        .origin_url
                        .as_deref()
                        .map(ForgeKind::from_origin_url)
                        .unwrap_or(ForgeKind::Unknown);
                    PanelItem::new(repo.repo_name)
                        .icon(forge.icon())
                        .plain_icon()
                        .secondary_text(repo.repo_owner)
                        .user_data(repo.repo_root.to_string_lossy().to_string())
                        .active(is_active)
                        .no_health()
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    /// Build the list of repo owner (user/org) items from the global registry,
    /// each tagged with a forge icon inferred from its origin URL.
    pub fn build_owner_items(registry: &rusqlite::Connection) -> Vec<PanelItem> {
        use codemark_core::storage::registry;
        if let Ok(owners) = registry::list_repo_owners_with_forge(registry) {
            owners
                .into_iter()
                .map(|(owner, forge)| {
                    PanelItem::new(owner.clone())
                        .icon(forge.icon())
                        .plain_icon()
                        .user_data(owner)
                        .no_health()
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    /// Build the list of authenticated account items from the global registry.
    ///
    /// Each item shows the username with a forge icon and the Codetours server
    /// URL inline as secondary text. Every listed account is active (logout
    /// removes its row), so no extra status marker is needed. Mirrors
    /// `codemark auth list`. Read-only.
    pub fn build_auth_account_items(registry: &rusqlite::Connection) -> Vec<PanelItem> {
        use codemark_core::storage::registry;
        match registry::list_accounts(registry, None) {
            Ok(accounts) if !accounts.is_empty() => accounts
                .into_iter()
                .map(|account| {
                    let forge = ForgeKind::from_forge_str(&account.forge_kind);
                    PanelItem::new(account.username)
                        .icon(forge.icon())
                        .plain_icon()
                        .secondary_text(account.server_url)
                        .no_health()
                })
                .collect(),
            Ok(_) => vec![
                PanelItem::new(format!(
                    "No accounts — default: {}",
                    codemark_core::DEFAULT_SERVER_URL
                ))
                .no_health()
                .color(crate::theme::palette().dim),
            ],
            Err(e) => vec![
                PanelItem::new(format!("Error: {e}"))
                    .no_health()
                    .color(crate::theme::palette().error),
            ],
        }
    }

    /// Build merged tags and branches items across multiple databases.
    ///
    /// Tags come from each repo's tags table, merged by name (a tag's name is
    /// its identity across repos). Every tag is listed whichever content tab is
    /// active; the count beside it is how many of that tab's items use it, and
    /// tags nothing on the tab uses are dimmed.
    pub fn build_tags_branches_items<'a>(
        dbs: impl Iterator<Item = &'a Database>,
        active_tab: ContentTab,
    ) -> (Vec<PanelItem>, Vec<PanelItem>) {
        // name -> (collections, bookmarks, tours), summed across repos.
        let mut all_tags: std::collections::BTreeMap<String, (usize, usize, usize)> =
            std::collections::BTreeMap::new();
        let mut all_branches = std::collections::HashSet::new();
        let mut tag_errors = Vec::new();
        let mut branch_errors = Vec::new();

        for db in dbs {
            match db.list_tags_with_usage() {
                Ok(tags) => {
                    for t in tags {
                        let usage = all_tags.entry(t.name).or_default();
                        usage.0 += t.collections;
                        usage.1 += t.bookmarks;
                    }
                }
                Err(e) => tag_errors.push(e.to_string()),
            }
            // The Tours tab lists only published or pulled collections, so
            // count only those there. Only computed when it's showing.
            if active_tab == ContentTab::Tours {
                for (tag, tours) in Self::tour_tag_counts(db) {
                    all_tags.entry(tag).or_default().2 += tours;
                }
            }
            match db.list_all_branches() {
                Ok(branches) => all_branches.extend(branches),
                Err(e) => branch_errors.push(e.to_string()),
            }
        }

        let palette = crate::theme::palette();
        let tags = if !tag_errors.is_empty() && all_tags.is_empty() {
            vec![
                PanelItem::new(format!("Error: {}", tag_errors.join(", ")))
                    .no_health()
                    .color(palette.error),
            ]
        } else if all_tags.is_empty() {
            vec![PanelItem::new("No tags found").no_health().color(palette.dim)]
        } else {
            all_tags
                .into_iter()
                .map(|(tag, (collections, bookmarks, tours))| {
                    let uses = match active_tab {
                        ContentTab::Bookmarks => bookmarks,
                        ContentTab::Collections => collections,
                        ContentTab::Tours => tours,
                    };
                    PanelItem::new(format!("#{tag}"))
                        .user_data(tag)
                        .metadata(uses.to_string())
                        .no_health()
                        .color(if uses == 0 { palette.dim } else { palette.marker })
                })
                .collect()
        };

        let branches = if !branch_errors.is_empty() && all_branches.is_empty() {
            vec![
                PanelItem::new(format!("Error: {}", branch_errors.join(", ")))
                    .no_health()
                    .color(crate::theme::palette().error),
            ]
        } else if all_branches.is_empty() {
            vec![PanelItem::new("No branches found").no_health().color(crate::theme::palette().dim)]
        } else {
            let mut sorted_branches: Vec<_> = all_branches.into_iter().collect();
            sorted_branches.sort();
            sorted_branches
                .into_iter()
                .map(|branch| PanelItem::new(&branch).user_data(branch).no_health().icon(""))
                .collect()
        };

        (tags, branches)
    }

    /// How many tours (published or pulled collections) use each tag.
    fn tour_tag_counts(db: &Database) -> std::collections::HashMap<String, usize> {
        let mut counts = std::collections::HashMap::new();
        let tours = db
            .list_collections()
            .unwrap_or_default()
            .into_iter()
            .filter(|(c, _)| c.published_at.is_some() || c.imported_from_url.is_some());
        for (collection, _) in tours {
            for tag in db.list_tags_for_collection(&collection.id).unwrap_or_default() {
                *counts.entry(tag.tag).or_default() += 1;
            }
        }
        counts
    }

    /// Build tours, collections, and bookmarks items.
    pub fn build_content_items(
        db: &Database,
        live: &std::collections::HashMap<String, HealthStatus>,
        bookmark_live: &std::collections::HashMap<String, HealthStatus>,
        repo_root: Option<&str>,
    ) -> (Vec<PanelItem>, Vec<PanelItem>, Vec<PanelItem>) {
        let mut collections_items = Vec::new();
        let mut tours_items = Vec::new();
        let worktrees = super::worktree_cache::for_db(db.path());

        if let Ok(collections) = db.list_collections() {
            for (c, count) in collections {
                let linked = super::worktree_cache::in_linked_worktree(&worktrees, &c);
                let health = super::collection_health_status(
                    c.health,
                    live.get(&super::health_key(repo_root, &c.id)).copied(),
                );

                let is_published = c.published_at.is_some();
                let branch = c.created_branch.clone().unwrap_or_else(|| "main".to_string());
                let name = c.name.clone();

                // Collections item - shows publish icon
                let collection_item = PanelItem::new(&name)
                    .linked_worktree(linked)
                    .secondary_text(&branch)
                    .metadata(format!("{count} steps"))
                    .health(health)
                    .published(is_published) // Only show icon on Collections tab
                    .created_at(c.created_at.clone())
                    .user_data(c.id.clone());

                collections_items.push(collection_item);

                // Tours item - show if published or imported (pulled from remote)
                let is_tour = is_published || c.imported_from_url.is_some();
                if is_tour {
                    let tour_item = PanelItem::new(&name)
                        .linked_worktree(linked)
                        .secondary_text(&branch)
                        .metadata(format!("{count} steps"))
                        .health(health)
                        .checkmark(true)
                        .user_data(c.id);
                    tours_items.push(tour_item);
                }
            }
        }

        // One GROUP BY per list build (per repo DB in multi-repo mode), never a
        // query per row.
        let membership = membership_counts_or_log(db);
        let bookmarks = match db.list_bookmarks(&BookmarkFilter::default()) {
            Ok(bookmarks) => bookmarks
                .iter()
                .map(|bm| {
                    let item = bookmark_to_panel_item_cached(bm, bookmark_live, repo_root);
                    mark_orphan(item, membership.as_ref(), &bm.id)
                })
                .collect(),
            Err(_) => Vec::new(),
        };

        (tours_items, collections_items, bookmarks)
    }

    /// Create panel 1 with Repos/Owners/Auth tabs.
    pub fn new_repos_accounts(db: &Database, registry: &rusqlite::Connection) -> Self {
        let repos_items = TabbedPanel::build_repo_items(db, registry);
        // Multi-select: toggling a repo adds/removes it from the query scope
        // (see `activate_context_selection`). `build_repo_items` marks exactly
        // the focus repo `.active(true)`, so startup shows one checked repo.
        let mut repos_panel = Panel::new("").bordered(false).multi_select(true);
        repos_panel = repos_panel.items(repos_items);

        // Move the cursor to the active repo (the one with the checkmark) so the
        // highlighted line matches it on startup instead of defaulting to the
        // first item. `set_selected` defers the scroll-into-view until the first
        // render (the panel has no area yet), keeping the active repo visible
        // even when the list is long enough to overflow the viewport.
        if let Some(active_idx) = repos_panel.all_items().iter().position(|item| item.is_active()) {
            tracing::debug!(target: "codemark::ui", active_idx, "selecting active repo on startup");
            repos_panel.set_selected(active_idx);
        }

        // Owners tab: repo owners (users/orgs); multi-select filters the Repos list.
        let owner_items = TabbedPanel::build_owner_items(registry);
        let owners = Panel::new("").items(owner_items).bordered(false).multi_select(true);

        // Auth tab: authenticated accounts; read-only.
        let auth_items = TabbedPanel::build_auth_account_items(registry);
        let auth = Panel::new("").items(auth_items).bordered(false);

        let tabs = TabSelection::new(vec![
            Tab::new(ContextTab::Repos.label()),
            Tab::new(ContextTab::Owners.label()),
            Tab::new(ContextTab::Auth.label()),
        ]);

        Self {
            tabs,
            panels: vec![
                TabContent::List(repos_panel),
                TabContent::List(owners),
                TabContent::List(auth),
            ],
            focused: false,
            last_area: std::cell::Cell::new(Rect::default()),
            pending_selection_change: std::cell::Cell::new(None),
            tab_changed: std::cell::Cell::new(false),
            sort_changed: std::cell::Cell::new(false),
            pane_number: Some(1),
            health_label: std::cell::Cell::new(None),
            linked: false,
        }
    }

    /// Create panel 2 with Tags/Branches tabs.
    pub fn new_tags_branches(db: &Database, active_tab: ContentTab) -> Self {
        let (tags_items, branches_items) =
            TabbedPanel::build_tags_branches_items(std::iter::once(db), active_tab);
        let tags_panel = Panel::new("").bordered(false).multi_select(true).items(tags_items);
        let branches_panel =
            Panel::new("").bordered(false).multi_select(true).items(branches_items);

        let mut tabs = TabSelection::new(vec![
            Tab::new(FiltersTab::Tags.label()),
            Tab::new(FiltersTab::Branches.label()),
        ]);
        tabs.set_visible_count(Self::filters_visible_tab_count(active_tab));

        Self {
            tabs,
            panels: vec![TabContent::List(tags_panel), TabContent::List(branches_panel)],
            focused: false,
            last_area: std::cell::Cell::new(Rect::default()),
            pending_selection_change: std::cell::Cell::new(None),
            tab_changed: std::cell::Cell::new(false),
            sort_changed: std::cell::Cell::new(false),
            pane_number: Some(2),
            health_label: std::cell::Cell::new(None),
            linked: false,
        }
    }

    /// Number of Filters panel tabs to show for the given active Content panel tab.
    ///
    /// Only Collections and Tours have an associated branch (by design), so the
    /// trailing Branches tab is hidden — leaving just Tags — whenever Bookmarks
    /// are active in Content panel.
    fn filters_visible_tab_count(active_tab: ContentTab) -> usize {
        match active_tab {
            ContentTab::Bookmarks => FiltersTab::Branches.index(),
            ContentTab::Collections | ContentTab::Tours => FiltersTab::all().len(),
        }
    }

    /// Show or hide Filters panel's trailing Branches tab based on the active Content panel
    /// tab. Bookmarks have no branch, so the Branches tab is hidden when they
    /// are active. See [`Self::filters_visible_tab_count`].
    pub fn sync_branches_tab_visibility(&mut self, active_tab: ContentTab) {
        self.tabs.set_visible_count(Self::filters_visible_tab_count(active_tab));
    }

    /// Create panel 3 with the Bookmarks/Collections/Tours tabs, laid out in the
    /// configured display `order`.
    pub fn new_tours_collections_bookmarks(db: &Database, order: &ContentTabOrder) -> Self {
        // Empty caches here (nothing resolved yet), so the health-key repo_root
        // is immaterial; pass the db's own root for consistency.
        let (tours_items, collections_items, bookmarks_items) = TabbedPanel::build_content_items(
            db,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            super::db_repo_root(db).as_deref(),
        );
        // Bookmarks and Collections expose the `S` sort cycle, so they start with
        // an explicit order (most recent first). Tours keep insertion order.
        let tours_panel = Panel::new("").bordered(false).items(tours_items);
        let collections_panel = Panel::new("")
            .bordered(false)
            .sort(crate::component::SortMethod::DateNewest)
            .items(collections_items);
        let bookmarks_panel = Panel::new("")
            .bordered(false)
            .sort(crate::component::SortMethod::DateNewest)
            .items(bookmarks_items);

        // `panels` runs parallel to the displayed tabs, so both are built in
        // the configured display order. Callers that address a panel by tab
        // identity go through `ContentTabOrder::position_of`.
        let mut by_identity = [
            Some(TabContent::List(bookmarks_panel)),
            Some(TabContent::List(collections_panel)),
            Some(TabContent::List(tours_panel)),
        ];
        let mut tab_labels = Vec::with_capacity(order.tabs().len());
        let mut panels = Vec::with_capacity(order.tabs().len());
        for tab in order.tabs() {
            tab_labels.push(Tab::new(tab.label()));
            // Each tab appears exactly once in a permutation, so the slot is
            // always still occupied here.
            if let Some(panel) = by_identity[tab.index()].take() {
                panels.push(panel);
            }
        }

        Self {
            tabs: TabSelection::new(tab_labels),
            panels,
            focused: false,
            last_area: std::cell::Cell::new(Rect::default()),
            pending_selection_change: std::cell::Cell::new(None),
            tab_changed: std::cell::Cell::new(false),
            sort_changed: std::cell::Cell::new(false),
            pane_number: Some(3),
            health_label: std::cell::Cell::new(None),
            linked: false,
        }
    }

    /// The Files list of bookmark creation mode, drawn in place of the Content
    /// panel (and answering to its `3` key) while the mode is on. Filled by
    /// the file finder.
    pub fn new_files() -> Self {
        Self {
            tabs: TabSelection::new(vec![Tab::new("Files")]),
            panels: vec![TabContent::List(Panel::new("").bordered(false))],
            focused: false,
            last_area: std::cell::Cell::new(Rect::default()),
            pending_selection_change: std::cell::Cell::new(None),
            tab_changed: std::cell::Cell::new(false),
            sort_changed: std::cell::Cell::new(false),
            pane_number: Some(3),
            health_label: std::cell::Cell::new(None),
            linked: false,
        }
    }

    /// Create steps/info/query tabs for right pane.
    pub fn new_steps_info(_db: &Database) -> Self {
        use crate::component::CodePreview;

        // Start with empty previews - content will be loaded when a bookmark is selected
        let preview = CodePreview::new("", "rs");

        let info = MarkdownPanel::new();

        let query_preview = CodePreview::new("", crate::component::highlight::QUERY_EXTENSION);

        let tabs = TabSelection::new(vec![Tab::new("Steps"), Tab::new("Info"), Tab::new("Query")]);

        Self {
            tabs,
            panels: vec![
                TabContent::Preview(preview),
                TabContent::Markdown(info),
                TabContent::Preview(query_preview),
            ],
            focused: false,
            last_area: std::cell::Cell::new(Rect::default()),
            pending_selection_change: std::cell::Cell::new(None),
            tab_changed: std::cell::Cell::new(false),
            sort_changed: std::cell::Cell::new(false),
            pane_number: Some(4),
            health_label: std::cell::Cell::new(None),
            linked: true,
        }
    }

    /// Create details/comments tabs for right pane bottom area.
    pub fn new_details_comments() -> Self {
        let details = MarkdownPanel::new();
        let comments = MarkdownPanel::new();

        let tabs = TabSelection::new(vec![Tab::new("Details"), Tab::new("Comments")]);

        Self {
            tabs,
            panels: vec![TabContent::Markdown(details), TabContent::Markdown(comments)],
            focused: false,
            last_area: std::cell::Cell::new(Rect::default()),
            pending_selection_change: std::cell::Cell::new(None),
            tab_changed: std::cell::Cell::new(false),
            sort_changed: std::cell::Cell::new(false),
            pane_number: Some(5),
            health_label: std::cell::Cell::new(None),
            linked: false,
        }
    }

    /// Get the last rendered area.
    pub fn last_area(&self) -> Rect {
        self.last_area.get()
    }

    /// Clear the cached render area so this panel is excluded from all mouse
    /// hit-testing (tab switching and nested forwarding) until it is rendered
    /// again. See the empty-area guard in [`Self::handle_event`].
    ///
    /// The left pane only draws the focused panel when expanded (Half/Full),
    /// leaving the others with a stale `last_area` from an earlier layout. Mouse
    /// routing still consults every panel, so without this a click on the
    /// expanded panel can land on a hidden panel's old tab row or nested list.
    /// The layout invalidates the non-rendered panels each frame to keep
    /// hit-testing in sync with what is actually on screen.
    pub fn invalidate_area(&self) {
        self.last_area.set(Rect::default());
    }

    /// Render the tabbed panel.
    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        let inner = self.render_frame(area, buf);

        // Render active panel content (full inner area, no separate tab row)
        let active_index = self.tabs.selected_index();
        if let Some(panel) = self.panels.get(active_index) {
            panel.render(inner, buf);
        }
        self.render_list_indicator(area, buf);
    }

    /// Render the panel squashed to a single title row, lazygit-style:
    /// `╶─Tags──────── 1 of 141 ─[2]─╴`. The tabs, sort glyph and pane-number
    /// badge stay on it, so a click on a tab or the bar still works (the layout
    /// focuses the panel and expands it), but the body isn't drawn and the
    /// nested panel receives no mouse input (see [`Self::is_collapsed`]).
    pub fn render_collapsed(&self, area: Rect, buf: &mut Buffer) {
        use unicode_width::UnicodeWidthStr;
        if area.is_empty() {
            self.invalidate_area();
            return;
        }
        let row = Rect { height: 1, ..area };

        // Draw the regular frame into a 3-row scratch buffer and keep its top
        // line, so the tab titles, badge and health label match the expanded
        // panel exactly (and the tab click ranges recorded while rendering it
        // stay valid: only the height differs).
        let scratch_area = Rect { height: 3, ..row };
        let mut scratch = Buffer::empty(scratch_area);
        self.render_frame(scratch_area, &mut scratch);
        self.last_area.set(row);
        for x in row.left()..row.right() {
            if let Some(cell) = buf.cell_mut((x, row.y)) {
                *cell = scratch[(x, row.y)].clone();
            }
        }

        let (focused, linked) = crate::browser::tabs::frame_focus(self.focused, self.linked);
        let border_color = crate::theme::palette().border(focused, linked);
        let border_style = Style::default().fg(border_color);
        let ends = if focused { ('╺', '╸') } else { ('╶', '╴') };
        for (x, glyph) in [(row.left(), ends.0), (row.right() - 1, ends.1)] {
            if let Some(cell) = buf.cell_mut((x, row.y)) {
                cell.set_char(glyph);
                cell.set_style(border_style);
            }
        }

        // The `n of m` indicator normally sits on the bottom border, which a
        // collapsed panel doesn't have: draw it on the title row, left of the
        // badge region, when it fits after the (possibly truncated) title.
        let active_index = self.tabs.selected_index();
        let Some(TabContent::List(panel)) = self.panels.get(active_index) else {
            return;
        };
        if panel.is_empty() {
            return;
        }
        let current = panel.selected_index().map_or(0, |i| i + 1);
        let indicator = format!(" {current} of {} ", panel.len());
        let indicator_width = indicator.width() as u16;
        let reserved = self.pane_number.map_or(1, |number| {
            crate::browser::tabs::top_border_reserved_width_full(
                number,
                self.active_sort_method().is_some(),
                self.health_label.get(),
            )
        });
        let indicator_end = row.right().saturating_sub(reserved + 1);
        let indicator_x = indicator_end.saturating_sub(indicator_width + 1);
        // Rightmost title cell: the last non-border glyph before the badge region.
        let title_end = (row.left() + 1..indicator_end)
            .rev()
            .find(|&x| !crate::browser::tabs::is_frame_horizontal(buf[(x, row.y)].symbol()))
            .unwrap_or(row.left());
        if indicator_x <= title_end + 1 {
            return;
        }
        buf.set_string(
            indicator_x,
            row.y,
            &indicator,
            Style::default().fg(crate::theme::palette().dim),
        );
    }

    /// Whether the last render squashed this panel to its title row
    /// ([`Self::render_collapsed`]). Its body isn't on screen, so mouse input
    /// must not reach the nested panel through that panel's stale area.
    pub fn is_collapsed(&self) -> bool {
        let area = self.last_area.get();
        !area.is_empty() && area.height < 3
    }

    /// Render the panel's frame and tabs, then let `body` draw the inside in
    /// place of the active tab's content.
    pub fn render_with_body(
        &self,
        area: Rect,
        buf: &mut Buffer,
        body: impl FnOnce(Rect, &mut Buffer),
    ) {
        let inner = self.render_frame(area, buf);
        body(inner, buf);
    }

    /// Render the border, inline tab titles and badges; returns the inner
    /// area for the active tab's content.
    fn render_frame(&self, area: Rect, buf: &mut Buffer) -> Rect {
        self.render_frame_as(area, buf, self.focused)
    }

    /// [`Self::render_frame`], with the border drawn as focused when
    /// `focused`: for a frame shared with another panel that may hold focus.
    pub fn render_frame_as(&self, area: Rect, buf: &mut Buffer, focused: bool) -> Rect {
        self.render_frame_with(area, buf, focused, &self.tabs)
    }

    /// Render only tab `index`: its title alone on the frame, its content
    /// inside. The panel's other tabs can't be switched to from here.
    pub fn render_single_tab(&self, area: Rect, buf: &mut Buffer, index: usize) {
        self.tabs.forget_positions();
        let inner = self.render_frame_with(area, buf, self.focused, &self.tabs.only(index));
        if let Some(panel) = self.panels.get(index) {
            panel.render(inner, buf);
        }
    }

    /// The frame for `tabs`, which are this panel's or a subset of them.
    fn render_frame_with(
        &self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        tabs: &TabSelection,
    ) -> Rect {
        self.last_area.set(area);

        // For multi-select list panels, surface the number of active (selected)
        // items as a `(n)` suffix on the tab title, e.g. "Tags (2)".
        let counts: Vec<Option<usize>> = self
            .panels
            .iter()
            .map(|panel| match panel {
                TabContent::List(p) if p.is_multi_select() => {
                    let count = p.active_item_count();
                    (count > 0).then_some(count)
                }
                _ => None,
            })
            .collect();

        // Flag each list tab whose results are currently narrowed by a filter,
        // so a filter glyph can be drawn beside its title.
        let filtered: Vec<bool> = self
            .panels
            .iter()
            .map(|panel| matches!(panel, TabContent::List(p) if p.is_filtered()))
            .collect();
        let mut tab_titles = tabs.render_as_titles_with_counts_and_filters(&counts, &filtered);

        // The active tab's sort glyph (if that tab's list has sorting enabled),
        // drawn just left of the pane-number badge.
        let sort_icon = self.active_sort_method().map(crate::browser::tabs::sort_method_icon);

        // When a pane-number badge is drawn on the right of the top border,
        // cap the (left-aligned) title width so a long tab row can't run into
        // the badge — otherwise it visually attaches to the last tab label and
        // corrupts the shortcut cue. Reserve the badge's columns (plus the sort
        // glyph, when shown) and the left corner. See `render_pane_number_badge`.
        if let Some(number) = self.pane_number {
            let health = self.health_label.get();
            let reserved = crate::browser::tabs::top_border_reserved_width_full(
                number,
                sort_icon.is_some(),
                health,
            );
            // `- 1` for the left corner the title sits after.
            let max_title_width = (area.width as usize).saturating_sub(reserved as usize + 1);
            tab_titles = crate::browser::tabs::truncate_line_to_width(tab_titles, max_title_width);
        }

        // Render outer border for the entire panel area with inline tabs
        let (focused, linked) = crate::browser::tabs::frame_focus(focused, self.linked);
        let border_color = crate::theme::palette().border(focused, linked);
        let border_style = Style::default().fg(border_color);

        let block = ratatui::widgets::Block::bordered()
            .border_type(crate::browser::tabs::frame_border_type(focused))
            .border_style(border_style)
            .title(tab_titles)
            .title_style(border_style)
            .title_alignment(ratatui::layout::Alignment::Left);

        let inner = block.inner(area);
        block.render(area, buf);

        // Extend the top border line after the ╭ character
        for i in 1..=BORDER_EXTENSION {
            let x = area.left() + i;
            let y = area.top();
            if x < area.right()
                && let Some(cell) = buf.cell_mut((x, y))
            {
                cell.set_char(crate::browser::tabs::frame_horizontal(focused));
                cell.set_style(border_style);
            }
        }

        // Draw the pane-number badge (e.g. `[3]`) on the top-right border as a
        // visual cue for the number-key shortcut that jumps focus here, plus the
        // active tab's sort glyph just to its left.
        if let Some(number) = self.pane_number {
            crate::browser::tabs::render_pane_number_badge(area, buf, number, border_style);
            if let Some(icon) = sort_icon {
                crate::browser::tabs::render_sort_icon(area, buf, number, icon, border_style);
            }
        }

        // Draw the health label (knockout text) just left of the sort-icon/badge.
        if let (Some(number), Some(health)) = (self.pane_number, self.health_label.get()) {
            crate::browser::tabs::render_health_label(
                area,
                buf,
                health,
                crate::theme::palette().accent,
                number,
                sort_icon.is_some(),
            );
        }
        inner
    }

    /// Render the `n of m` selection indicator on the bottom border of a list
    /// tab.
    fn render_list_indicator(&self, area: Rect, buf: &mut Buffer) {
        let active_index = self.tabs.selected_index();
        if let Some(TabContent::List(panel)) = self.panels.get(active_index)
            && !panel.is_empty()
        {
            let current = panel.selected_index().map_or(0, |i| i + 1);
            let total = panel.len();
            let indicator = format!(" {current} of {total} ");
            let indicator_width = indicator.len() as u16;

            // Position on bottom border, aligned right (shift left by 1 to avoid corner)
            let x = area.right().saturating_sub(indicator_width + 1);
            let y = area.bottom() - 1;

            if x > area.left() {
                let indicator_style = if crate::browser::tabs::frame_focus(self.focused, false).0 {
                    Style::default().fg(crate::theme::palette().accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(crate::theme::palette().dim)
                };

                // Render the indicator by modifying the border cells
                for (i, c) in indicator.chars().enumerate() {
                    let cx = x + i as u16;
                    if let Some(cell) = buf.cell_mut((cx, y)) {
                        cell.set_char(c);
                        cell.set_style(indicator_style);
                    }
                }
            }
        }
    }

    /// Handle an event.
    /// Returns true if event was handled.
    pub fn handle_event(&mut self, event: &Event) -> bool {
        // A panel that wasn't drawn this frame has an invalidated (empty) area,
        // so it is off-screen. Ignore mouse events entirely rather than routing
        // them by position: neither this panel's tab row nor its nested panel
        // owns live coordinates, and the caller (`LeftPane::handle_event`)
        // dispatches every mouse event to every panel. Without this guard a
        // hidden panel would still forward clicks/scrolls to its active nested
        // panel against stale cached coordinates, stealing input from the
        // visible, expanded panel.
        if matches!(event, Event::Mouse(_)) && self.last_area.get().is_empty() {
            return false;
        }

        // Check for tab switching with [ and ] or mouse click
        let old_index = self.tabs.selected_index();
        let mut tab_changed = false;
        // Set when a click landed on the top-border sort glyph; suppresses tab
        // hit-testing and body forwarding for that same click.
        let mut sort_cycled = false;
        match event {
            Event::Key(key) => match key.code {
                ratatui::crossterm::event::KeyCode::Char(']') => {
                    self.tabs.next();
                    tab_changed = true;
                }
                ratatui::crossterm::event::KeyCode::Char('[') => {
                    self.tabs.previous();
                    tab_changed = true;
                }
                _ => {}
            },
            Event::Mouse(mouse) => {
                use ratatui::crossterm::event::MouseButton;
                if matches!(
                    mouse.kind,
                    ratatui::crossterm::event::MouseEventKind::Down(MouseButton::Left)
                ) {
                    let area = self.last_area.get();
                    // Check if click is on the top border (where tabs are)
                    // mouse.row is y (vertical), mouse.column is x (horizontal)
                    if mouse.row == area.top()
                        && mouse.column >= area.left()
                        && mouse.column < area.right()
                    {
                        // A click on the top-border sort glyph cycles the active
                        // list's order, mirroring the `S` shortcut. Only fires
                        // when the active tab exposes sorting (the glyph is drawn).
                        if let Some(number) = self.pane_number
                            && self.active_sort_method().is_some()
                            && let Some((sx, ex)) =
                                crate::browser::tabs::sort_icon_hit_range(area, number)
                            && mouse.column >= sx
                            && mouse.column < ex
                            && let Some(panel) = self.active_panel_mut()
                        {
                            panel.cycle_sort();
                            self.sort_changed.set(true);
                            sort_cycled = true;
                        }
                        // Calculate x position relative to the panel's left edge
                        let relative_x = mouse.column - area.left();
                        // The tab click ranges are recorded before the title is
                        // truncated to make room for the pane-number badge, so
                        // ignore clicks past that same reserved boundary — they
                        // land on hidden title cells or the badge, not a tab.
                        let in_visible_title_region = match self.pane_number {
                            Some(number) => {
                                let reserved = crate::browser::tabs::top_border_reserved_width_full(
                                    number,
                                    self.active_sort_method().is_some(),
                                    self.health_label.get(),
                                );
                                relative_x <= area.width.saturating_sub(reserved + 1)
                            }
                            None => true,
                        };
                        if !sort_cycled
                            && in_visible_title_region
                            && self.tabs.handle_click(relative_x, mouse.row)
                        {
                            tab_changed = true;
                        }
                    }
                }
            }
            _ => {}
        }

        // A filter is pane-scoped (one query applied to the active tab), so on
        // an actual tab switch clear every tab's filter and flag the change so
        // the owning layout can drop the pane's stored filter. Without this the
        // filter would visually carry over to the newly active tab.
        let active_index = self.tabs.selected_index();
        if active_index != old_index {
            self.clear_filters();
            self.tab_changed.set(true);
        }

        // Forward to active panel. A tab switch or a sort-glyph click already
        // consumed the event, so don't also forward it to the nested panel.
        let handled = if tab_changed || sort_cycled {
            true
        } else if matches!(event, Event::Mouse(_)) && self.is_collapsed() {
            false
        } else if let Some(panel) = self.panels.get_mut(active_index) {
            panel.handle_event(event)
        } else {
            false
        };

        // Capture selection changes for the active list panel (bookmarks,
        // collections, or tours) so the right pane can live-update its preview.
        // This also fires when switching tabs, surfacing the newly active
        // panel's current selection.
        if let Some(TabContent::List(panel)) = self.panels.get_mut(active_index)
            && let Some(id) = panel.take_selection_change()
        {
            self.pending_selection_change.set(Some(id));
        }

        handled
    }

    /// Take the pending selection change (bookmark ID) if any.
    pub fn take_selection_change(&self) -> Option<String> {
        self.pending_selection_change.take()
    }

    /// Take (and reset) the flag indicating the active tab changed during the
    /// last `handle_event`. Used by the layout to clear the pane's stored
    /// filter so it does not carry over to the newly active tab.
    pub fn take_tab_changed(&self) -> bool {
        self.tab_changed.replace(false)
    }

    /// Take (and reset) the flag indicating a top-border sort-glyph click cycled
    /// the active list's order during the last `handle_event`. The layout drains
    /// this to refresh the preview, mirroring the `S` keyboard shortcut.
    pub fn take_sort_changed(&self) -> bool {
        self.sort_changed.replace(false)
    }

    /// Clear any active filter on every tab's list panel.
    pub fn clear_filters(&mut self) {
        for panel in &mut self.panels {
            if let TabContent::List(p) = panel {
                p.set_filter("");
            }
        }
    }

    /// Set focus state.
    pub fn set_focus(&mut self, focused: bool) {
        self.focused = focused;
        for panel in &mut self.panels {
            panel.set_focus(focused);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codemark_core::engine::bookmark::{Collection, Visibility};
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use std::path::Path;
    use tempfile::TempDir;

    /// A bookmark with a distinct id/query/path/author/timestamp for merge tests.
    fn sample_bookmark(
        id: &str,
        file_path: &str,
        author: Option<&str>,
        created_at: &str,
    ) -> Bookmark {
        Bookmark {
            id: id.to_string(),
            query: format!("(function_item name: (identifier) @name (#eq? @name \"{id}\"))"),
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
            created_at: created_at.to_string(),
            created_by: author.map(|a| a.to_string()),
            current_resolution_id: None,
            repo_id: None,
            tags: Vec::new(),
            annotations: Vec::new(),
            comments: Vec::new(),
        }
    }

    fn sample_collection(id: &str, name: &str, created_at: &str) -> Collection {
        Collection {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            visibility: Visibility::Private,
            created_at: created_at.to_string(),
            created_by: None,
            created_branch: Some("feature-x".to_string()),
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

    /// Create a temp repo directory named `name` with a db seeded via `seed`.
    /// Returns the tempdir (keep alive), the repo root, and the open db.
    fn temp_repo(
        name: &str,
        seed: impl FnOnce(&Database),
    ) -> (TempDir, std::path::PathBuf, Database) {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path().join(name);
        let db_path = root.join(".codemark").join("codemark.db");
        let db = Database::create(&db_path).expect("create db");
        seed(&db);
        (tmp, root, db)
    }

    #[test]
    fn merged_single_repo_matches_build_content_items() {
        let live = std::collections::HashMap::new();
        let bookmark_live = std::collections::HashMap::new();
        let (_tmp, root, db) = temp_repo("codemark", |db| {
            db.insert_bookmark(&sample_bookmark(
                "bm-1",
                "src/main.rs",
                Some("alice"),
                "2026-01-01T00:00:00Z",
            ))
            .unwrap();
            db.insert_bookmark(&sample_bookmark(
                "bm-2",
                "src/config.rs",
                Some("bob"),
                "2026-01-02T00:00:00Z",
            ))
            .unwrap();
            db.insert_collection(&sample_collection("col-1", "Tour", "2026-01-03T00:00:00Z"))
                .unwrap();
        });

        let (_tours, want_collections, want_bookmarks) = TabbedPanel::build_content_items(
            &db,
            &live,
            &bookmark_live,
            Some(root.to_string_lossy().as_ref()),
        );
        let (got_collections, got_bookmarks) =
            build_merged_content(std::iter::once((root.as_path(), &db)), &live, &bookmark_live);

        // Same order and count.
        assert_eq!(got_bookmarks.len(), want_bookmarks.len());
        assert_eq!(got_collections.len(), want_collections.len());

        // Visible fields identical (the only added state is the repo tag).
        for (got, want) in got_bookmarks.iter().zip(&want_bookmarks) {
            assert_eq!(got.text(), want.text());
            assert_eq!(got.get_emphasis(), want.get_emphasis());
            assert_eq!(got.get_metadata(), want.get_metadata());
            assert_eq!(got.get_secondary_text(), want.get_secondary_text());
            assert_eq!(got.user_data, want.user_data);
            assert_eq!(got.created_at_str(), want.created_at_str());
        }
        for (got, want) in got_collections.iter().zip(&want_collections) {
            assert_eq!(got.text(), want.text());
            assert_eq!(got.get_emphasis(), want.get_emphasis());
            assert_eq!(got.get_metadata(), want.get_metadata());
            assert_eq!(got.get_secondary_text(), want.get_secondary_text());
            assert_eq!(got.user_data, want.user_data);
            assert_eq!(got.created_at_str(), want.created_at_str());
        }

        // Repo tag is set even for a single repo (for per-item db resolution).
        assert!(got_bookmarks.iter().all(|i| i.repo_name() == Some("codemark")));
        assert!(got_collections.iter().all(|i| i.repo_name() == Some("codemark")));
    }

    #[test]
    fn merged_multi_repo_tags_and_swaps_author() {
        let live = std::collections::HashMap::new();
        let bookmark_live = std::collections::HashMap::new();

        let (_a, root_a, db_a) = temp_repo("repo_a", |db| {
            db.insert_bookmark(&sample_bookmark(
                "a-bm",
                "src/a.rs",
                Some("alice"),
                "2026-01-01T00:00:00Z",
            ))
            .unwrap();
            db.insert_collection(&sample_collection("a-col", "ACol", "2026-01-01T00:00:00Z"))
                .unwrap();
        });
        let (_b, root_b, db_b) = temp_repo("repo_b", |db| {
            db.insert_bookmark(&sample_bookmark(
                "b-bm",
                "src/b.rs",
                Some("bob"),
                "2026-01-02T00:00:00Z",
            ))
            .unwrap();
            db.insert_collection(&sample_collection("b-col", "BCol", "2026-01-02T00:00:00Z"))
                .unwrap();
        });

        let repos: Vec<(&Path, &Database)> =
            vec![(root_a.as_path(), &db_a), (root_b.as_path(), &db_b)];
        let (collections, bookmarks) =
            build_merged_content(repos.into_iter(), &live, &bookmark_live);

        // Each bookmark is tagged with its repo, and in multi mode the metadata
        // is the repo name (not the author).
        for bm in &bookmarks {
            let repo = bm.repo_name().expect("repo tag");
            assert!(repo == "repo_a" || repo == "repo_b");
            assert_eq!(bm.get_metadata(), Some(repo));
            assert_ne!(bm.get_metadata(), Some("alice"));
            assert_ne!(bm.get_metadata(), Some("bob"));
        }

        // Collections' secondary_text is the repo name (not the branch) in multi.
        for col in &collections {
            let repo = col.repo_name().expect("repo tag");
            assert_eq!(col.get_secondary_text(), Some(repo));
            assert_ne!(col.get_secondary_text(), Some("feature-x"));
        }
    }

    #[test]
    fn merged_multi_repo_sorted_by_created_at_desc() {
        let live = std::collections::HashMap::new();
        let bookmark_live = std::collections::HashMap::new();

        // repo_a holds the oldest and newest; repo_b holds the middle one, so a
        // correct descending sort must interleave across repos.
        let (_a, root_a, db_a) = temp_repo("repo_a", |db| {
            db.insert_bookmark(&sample_bookmark(
                "a-old",
                "src/old.rs",
                Some("alice"),
                "2026-01-01T00:00:00Z",
            ))
            .unwrap();
            db.insert_bookmark(&sample_bookmark(
                "a-new",
                "src/new.rs",
                Some("alice"),
                "2026-01-03T00:00:00Z",
            ))
            .unwrap();
        });
        let (_b, root_b, db_b) = temp_repo("repo_b", |db| {
            db.insert_bookmark(&sample_bookmark(
                "b-mid",
                "src/mid.rs",
                Some("bob"),
                "2026-01-02T00:00:00Z",
            ))
            .unwrap();
        });

        let repos: Vec<(&Path, &Database)> =
            vec![(root_a.as_path(), &db_a), (root_b.as_path(), &db_b)];
        let (_collections, bookmarks) =
            build_merged_content(repos.into_iter(), &live, &bookmark_live);

        let order: Vec<&str> = bookmarks.iter().filter_map(|b| b.created_at_str()).collect();
        assert_eq!(
            order,
            vec!["2026-01-03T00:00:00Z", "2026-01-02T00:00:00Z", "2026-01-01T00:00:00Z"]
        );
    }

    fn two_tab_panel() -> TabbedPanel {
        let p1 = Panel::new("").items(vec![PanelItem::new("alpha"), PanelItem::new("beta")]);
        let p2 = Panel::new("").items(vec![PanelItem::new("gamma")]);
        TabbedPanel {
            tabs: TabSelection::new(vec![Tab::new("A"), Tab::new("B")]),
            panels: vec![TabContent::List(p1), TabContent::List(p2)],
            focused: false,
            last_area: std::cell::Cell::new(Rect::default()),
            pending_selection_change: std::cell::Cell::new(None),
            tab_changed: std::cell::Cell::new(false),
            sort_changed: std::cell::Cell::new(false),
            pane_number: None,
            health_label: std::cell::Cell::new(None),
            linked: false,
        }
    }

    /// A pane with a badge and a sortable active list, for exercising the
    /// top-border sort-glyph click.
    fn sortable_panel() -> TabbedPanel {
        let p1 = Panel::new("").sort(crate::component::SortMethod::DateNewest).items(vec![
            PanelItem::new("a").created_at("2024-01-01T00:00:00Z"),
            PanelItem::new("b").created_at("2026-01-01T00:00:00Z"),
        ]);
        let p2 = Panel::new("").items(vec![PanelItem::new("x")]);
        TabbedPanel {
            tabs: TabSelection::new(vec![Tab::new("A"), Tab::new("B")]),
            panels: vec![TabContent::List(p1), TabContent::List(p2)],
            focused: false,
            last_area: std::cell::Cell::new(Rect::default()),
            pending_selection_change: std::cell::Cell::new(None),
            tab_changed: std::cell::Cell::new(false),
            sort_changed: std::cell::Cell::new(false),
            pane_number: Some(3),
            health_label: std::cell::Cell::new(None),
            linked: false,
        }
    }

    fn left_click(col: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn test_sort_glyph_click_cycles_sort_without_switching_tab() {
        let mut panel = sortable_panel();
        let area = Rect::new(0, 0, 40, 6);
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);

        assert_eq!(panel.active_sort_method(), Some(crate::component::SortMethod::DateNewest));

        // The glyph slot sits just left of the `[3]` badge: badge left edge is at
        // right - badge_width - 2 = 40 - 3 - 2 = 35, so the glyph is at col 33.
        let (sx, ex) = crate::browser::tabs::sort_icon_hit_range(area, 3).unwrap();
        assert!(sx <= 33 && 33 < ex);

        assert!(panel.handle_event(&left_click(33, 0)));
        // Cycled to the next method, stayed on tab 0, and raised the drain flag.
        assert_eq!(panel.active_sort_method(), Some(crate::component::SortMethod::DateOldest));
        assert_eq!(panel.tabs.selected_index(), 0);
        assert!(panel.take_sort_changed());
        assert!(!panel.take_sort_changed());
    }

    #[test]
    fn test_top_border_click_outside_glyph_does_not_cycle_sort() {
        let mut panel = sortable_panel();
        let area = Rect::new(0, 0, 40, 6);
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);

        // A click on the tab-title region (the second tab, "B", at col 5)
        // switches tabs rather than touching the sort order.
        panel.handle_event(&left_click(5, 0));
        assert_eq!(panel.tabs.selected_index(), 1);
        assert!(!panel.take_sort_changed());
        assert!(panel.take_tab_changed());
    }

    #[test]
    fn test_tab_switch_clears_filter_and_flags_change() {
        let mut panel = two_tab_panel();
        panel.active_panel_mut().unwrap().set_filter("alp");
        assert!(panel.active_panel().unwrap().is_filtered());

        // Switching tabs clears every tab's filter and raises the change flag.
        let next = Event::Key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        panel.handle_event(&next);

        assert_eq!(panel.tabs.selected_index(), 1);
        assert!(panel.take_tab_changed());
        // The flag is drained on read.
        assert!(!panel.take_tab_changed());
        for content in &panel.panels {
            if let TabContent::List(p) = content {
                assert!(!p.is_filtered());
            }
        }
    }

    /// Mouse input is honored only while the panel's cached render area is live.
    /// After `invalidate_area` (which the left pane calls each frame for panels
    /// it doesn't draw when expanded), both a tab-row click *and* a body click
    /// forwarded to the nested list must be ignored — otherwise a click in an
    /// expanded pane lands on a hidden panel's stale tab row or list row.
    #[test]
    fn test_invalidated_area_ignores_mouse_events() {
        let mut panel = two_tab_panel();
        // The nested list only acts on a Down while focused (see `Panel::handle_event`).
        panel.set_focus(true);
        let area = Rect::new(0, 0, 20, 6);
        let mut buf = Buffer::empty(area);

        // First render records the tab click boundaries on the top border.
        panel.render(area, &mut buf);
        assert_eq!(panel.tabs.selected_index(), 0);

        // Column landing on the second tab's title. With BORDER_EXTENSION (2),
        // tab "A" occupies cols 2..4 (" A " minus its leading offset), a
        // separator sits at 4, and tab "B" starts at col 5.
        let tab_b_col = 5u16;
        let click = |col: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        // A click on the second tab switches to it, and a click on a body row
        // selects that nested-list item — proving the coordinates are live.
        assert!(panel.handle_event(&click(tab_b_col, area.top())));
        assert_eq!(panel.tabs.selected_index(), 1);
        panel.tabs.set_selected(0);
        assert!(panel.handle_event(&click(area.left() + 1, area.top() + 2)));
        let selected_after_body_click = panel.active_panel().unwrap().selected_index();

        // Invalidate the cached area as the left pane does for a panel it stops
        // rendering. The identical clicks must now be no-ops: the panel is
        // off-screen, so neither its tab row nor its nested list owns a hit-test
        // region.
        panel.invalidate_area();
        assert!(!panel.handle_event(&click(tab_b_col, area.top())));
        assert_eq!(panel.tabs.selected_index(), 0);
        assert!(!panel.handle_event(&click(area.left() + 1, area.top() + 3)));
        assert_eq!(panel.active_panel().unwrap().selected_index(), selected_after_body_click);
    }

    #[test]
    fn test_non_tab_key_keeps_filter() {
        let mut panel = two_tab_panel();
        panel.active_panel_mut().unwrap().set_filter("alp");

        // A non-tab key doesn't switch tabs, so the filter and flag are untouched.
        let down = Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        panel.handle_event(&down);

        assert_eq!(panel.tabs.selected_index(), 0);
        assert!(!panel.take_tab_changed());
        assert!(panel.active_panel().unwrap().is_filtered());
    }

    /// Only a collection whose branch is checked out in a *linked* worktree is
    /// marked; one on the main checkout's branch or on a branch with no
    /// worktree is not.
    #[test]
    fn only_collections_in_a_linked_worktree_are_marked() {
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        let (tmp, root, db) = temp_repo("repo", |db| {
            for (id, branch) in [("in-wt", "feature-x"), ("on-main", "main"), ("no-wt", "gone")] {
                let mut c = sample_collection(id, id, "2026-01-01T00:00:00Z");
                c.created_branch = Some(branch.to_string());
                db.insert_collection(&c).unwrap();
            }
        });
        std::fs::write(root.join(".gitignore"), ".codemark/\n").unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        git(&root, &["branch", "feature-x"]);
        let wt = tmp.path().join("wt");
        git(&root, &["worktree", "add", "-q", wt.to_str().unwrap(), "feature-x"]);

        let empty = std::collections::HashMap::new();
        let (_, collections, _) = TabbedPanel::build_content_items(&db, &empty, &empty, None);
        let linked: Vec<&str> =
            collections.iter().filter(|i| i.is_linked_worktree()).map(|i| i.text()).collect();
        assert_eq!(linked, vec!["in-wt"]);
    }
}
