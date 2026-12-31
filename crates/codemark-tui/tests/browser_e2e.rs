//! End-to-end UI tests for the browser layout.
//!
//! These tests drive [`BrowserLayout`] the same way the real event loop does —
//! by feeding it [`Event`]s and rendering into a ratatui [`TestBackend`] — but
//! without a terminal or PTY. The rendered buffer is captured as text and
//! snapshotted with `insta`, so a test reads as "feed these keys → the screen
//! looks like this".
//!
//! ## Sandboxing
//!
//! [`BrowserLayout::new`] opens the *global* registry (resolved from
//! `CODEMARK_DATA_DIR` / `XDG_*`) and the per-repo database. To keep tests
//! hermetic we point every directory at a fresh `TempDir` via [`Sandbox`], so a
//! test never reads or writes the developer's real codemark state.
//!
//! ## What this covers (and what it doesn't)
//!
//! `BrowserLayout` owns nearly all of the TUI's behavior, so testing it
//! directly gives high coverage. The top-level glue in `main.rs` (the global
//! `q`/`?`/`/`/`Esc` keys and the mode/focus transitions) lives outside the
//! layout and is *not* exercised here — if that grows, extract it into a
//! testable function and add cases below.

use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use codemark_core::engine::bookmark::{Bookmark, BookmarkHealth};
use codemark_core::storage::db::Database;
use codemark_tui::browser::{BrowserLayout, ContentTab, FocusArea};
use codemark_tui::event::{Event, EventHandler, EventHandlerConfig};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tempfile::TempDir;

/// Process-wide lock guarding the environment variables that select the global
/// registry/config directories. Tests mutate `std::env`, which is global and
/// not thread-safe, so they must run one at a time. `cargo test` runs tests in
/// parallel by default; this serializes only the env-sensitive setup.
fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

/// A fully sandboxed codemark environment: a temp directory standing in for the
/// global data/config/cache dirs, plus an isolated per-repo database.
///
/// Holds the env lock for its lifetime so concurrent tests don't clobber each
/// other's environment. Fields drop in declaration order (`db` → `_tmp` →
/// `_guard`), which is what we want: the database is closed before its
/// `TempDir` is removed, and the env lock is released last.
struct Sandbox {
    db: Database,
    _tmp: TempDir,
    _guard: MutexGuard<'static, ()>,
}

impl Sandbox {
    /// Build a sandbox with an empty database.
    fn new() -> Self {
        let guard = env_lock();
        let tmp = TempDir::new().expect("create temp dir");

        // Point every global-state lookup at the sandbox. These are read by
        // `codemark_core::config::{global_data_dir, global_config_dir}` and
        // honored on all platforms.
        // SAFETY: env access is serialized by the held `env_lock` guard.
        unsafe {
            std::env::set_var("CODEMARK_DATA_DIR", tmp.path().join("data"));
            std::env::set_var("XDG_CONFIG_HOME", tmp.path().join("config"));
            std::env::set_var("XDG_DATA_HOME", tmp.path().join("data"));
            std::env::set_var("XDG_CACHE_HOME", tmp.path().join("cache"));
        }

        let db_path = tmp.path().join("repo").join(".codemark").join("codemark.db");
        let db = Database::create(&db_path).expect("create sandbox database");

        Self { db, _tmp: tmp, _guard: guard }
    }

    /// Build a sandbox pre-seeded with `bookmarks`.
    fn with_bookmarks(bookmarks: impl IntoIterator<Item = Bookmark>) -> Self {
        let sandbox = Self::new();
        for bm in bookmarks {
            sandbox.db.insert_bookmark(&bm).expect("seed bookmark");
        }
        sandbox
    }

    /// Absolute path to the sandbox repo root (the directory the database's
    /// `.codemark/` lives in). Bookmark `file_path`s resolve relative to this.
    fn repo_root(&self) -> std::path::PathBuf {
        self._tmp.path().join("repo")
    }

    /// Write a source file into the sandbox repo at `rel_path` (relative to the
    /// repo root). Seeding the real file makes live resolution succeed so the
    /// preview pane renders deterministic content instead of a machine-specific
    /// "could not load file /var/folders/..." error path.
    fn write_repo_file(&self, rel_path: &str, contents: &str) {
        let full = self.repo_root().join(rel_path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create source dir");
        }
        std::fs::write(full, contents).expect("write source file");
    }

    /// Pin the Content panel to the historical `Bookmarks, Collections, Tours`
    /// order via a repo-local config.
    ///
    /// The shipped default config opens on Collections, but tests that snapshot
    /// the *Bookmarks* startup screen need Bookmarks selected by `BrowserLayout::new`
    /// so its preview resolves synchronously — switching tabs afterwards goes
    /// through the async path and renders a loading spinner instead of code.
    /// This also exercises the upgrade path, where an existing config without
    /// `content_tab_order` keeps the original layout.
    fn write_legacy_tab_order_config(&self) {
        let codemark_dir = self.repo_root().join(".codemark");
        std::fs::create_dir_all(&codemark_dir).expect("create .codemark dir");
        std::fs::write(
            codemark_dir.join("config.toml"),
            "[tui]\ncontent_tab_order = [\"bookmarks\", \"collections\", \"tours\"]\n",
        )
        .expect("write config.toml");
    }

    /// Write a layered config that makes the layout consider itself "logged in"
    /// (a named server carrying a token resolves to usable credentials), so the
    /// login-gated Tours tab is visible. Config lives alongside the database in
    /// `repo/.codemark/`, which is where `Config::load_layered` reads it from.
    fn write_logged_in_config(&self) {
        let codemark_dir = self.repo_root().join(".codemark");
        std::fs::create_dir_all(&codemark_dir).expect("create .codemark dir");
        std::fs::write(
            codemark_dir.join("config.toml"),
            "[codetours]\n\
             default_server = \"remote\"\n\n\
             [[codetours.servers]]\n\
             name = \"remote\"\n\
             url = \"http://example.com\"\n\
             token = \"test-token\"\n",
        )
        .expect("write config.toml");
    }
}

/// A minimal valid bookmark for seeding. `id`/`query`/`file_path` are the
/// fields that surface in the list UI; everything else is a sensible default.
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

/// Construct a `BrowserLayout` over the sandbox database. Requires a tokio
/// runtime in scope because `BrowserLayout::new` spawns a background live-health
/// task — annotate tests with `#[tokio::test(flavor = "multi_thread", worker_threads = 2)]`.
fn make_layout(sandbox: Sandbox) -> (BrowserLayout, Sandbox) {
    // Drop the receiver: tests that don't pump self-sent events don't need it.
    let (layout, sandbox, _rx) = make_layout_with_rx(sandbox);
    (layout, sandbox)
}

/// Like [`make_layout`], but also returns the event handler's receiver so a test
/// can pump events the layout sends to itself (e.g. the `SearchResults` that an
/// FTS `execute_search` posts back through the channel).
fn make_layout_with_rx(
    sandbox: Sandbox,
) -> (BrowserLayout, Sandbox, tokio::sync::mpsc::Receiver<Event>) {
    // A real event handler; its background event loop polls a terminal we never
    // touch in tests, but `BrowserLayout` needs a handle to send custom events.
    // Disable mouse capture and bracketed paste: the default config writes their
    // enable escape sequences to stdout (with no matching cleanup), which would
    // leave an interactive shell in a broken state after the test process exits.
    let (rx, handler) = EventHandler::with_receiver(
        EventHandlerConfig::default()
            .tick_rate(Duration::from_millis(100))
            .enable_mouse(false)
            .enable_paste(false),
    )
    .expect("event handler");

    // `Database` isn't `Clone`, so move it out of the sandbox into the layout
    // and rebuild the sandbox shell to keep the env/tempdir alive for the test.
    let Sandbox { db, _tmp, _guard } = sandbox;
    let layout = BrowserLayout::new(db, handler);
    // Reopen a handle so callers can still query the DB if needed. Cheap: same
    // file, fresh connection.
    let db_path = _tmp.path().join("repo").join(".codemark").join("codemark.db");
    let db = Database::open(&db_path).expect("reopen sandbox database");
    (layout, Sandbox { db, _tmp, _guard }, rx)
}

/// Drain any events the layout has posted to its own channel and feed them back
/// through `handle_event`, mimicking one turn of the real event loop. The
/// unbounded→bounded forwarding runs on a spawned task, so give it a moment to
/// deliver before draining.
async fn pump_pending_events(
    layout: &mut BrowserLayout,
    rx: &mut tokio::sync::mpsc::Receiver<Event>,
) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(event) = rx.try_recv() {
        layout.handle_event(&event);
    }
}

/// Feed a single character key.
fn key_char(layout: &mut BrowserLayout, c: char) -> bool {
    layout.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
}

/// Switch the Content panel to `target` by pressing `]` the right number of
/// times for the configured tab order.
///
/// Tests address tabs by identity, not by a fixed number of keypresses, because
/// `[tui].content_tab_order` decides where each tab sits — the sandbox gets the shipped
/// default config, which opens on Collections. Driving the real keybinding keeps
/// the tab-change side effects (preview refresh, tag reload) in play.
fn select_content_tab(layout: &mut BrowserLayout, target: ContentTab) {
    for _ in 0..layout.content_tab_steps_to(target) {
        key_char(layout, ']');
    }
    assert_eq!(
        layout.content_tab(),
        Some(target),
        "failed to switch the Content panel to {target:?}"
    );
}

/// Feed an arbitrary key code (e.g. `KeyCode::Down`, `KeyCode::Enter`).
/// Part of the harness toolkit; not every test uses it yet.
#[allow(dead_code)]
fn key_code(layout: &mut BrowserLayout, code: KeyCode) -> bool {
    layout.handle_event(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
}

/// Feed a string of characters in order (e.g. typing into a filter).
/// Part of the harness toolkit; not every test uses it yet.
#[allow(dead_code)]
fn type_str(layout: &mut BrowserLayout, s: &str) {
    for c in s.chars() {
        key_char(layout, c);
    }
}

/// Render the layout into a fixed-size `TestBackend` and return the screen as a
/// newline-joined string of trimmed rows — stable input for snapshotting.
/// Render only the left sidebar's columns, dropping the right preview pane.
///
/// Lets a test assert that a row is *absent* from the lists without the right
/// pane's preview of the same file producing a false match.
fn left_pane_text(layout: &BrowserLayout, width: u16, height: u16) -> String {
    render_to_string(layout, width, height)
        .lines()
        .map(|line| line.chars().take(40).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_to_string(layout: &BrowserLayout, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|f| {
            layout.render(f.area(), f.buffer_mut());
        })
        .expect("draw");

    let buffer = terminal.backend().buffer();
    let mut lines = Vec::with_capacity(height as usize);
    for y in 0..height {
        let mut line = String::with_capacity(width as usize);
        for x in 0..width {
            line.push_str(buffer[(x, y)].symbol());
        }
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_database_renders_and_focuses_repos_pane() {
    let sandbox = Sandbox::new();
    let (layout, _sandbox) = make_layout(sandbox);

    // With no bookmarks, the layout starts focused on the repos pane so the
    // user can pick a repository (see `BrowserLayout::new`).
    assert_eq!(layout.focus(), FocusArea::ContextPanel);

    insta::assert_snapshot!(render_to_string(&layout, 100, 30));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeded_bookmarks_render_in_list() {
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
    ]);
    // Seed the real source files so live resolution succeeds and the preview is
    // deterministic (no absolute temp path leaking into the snapshot).
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    // This test snapshots the Bookmarks startup screen, so pin Bookmarks first.
    sandbox.write_legacy_tab_order_config();
    let (layout, _sandbox) = make_layout(sandbox);

    // A non-empty database focuses the content pane on startup.
    assert_eq!(layout.focus(), FocusArea::ContentPanel);
    assert_eq!(layout.content_tab(), Some(ContentTab::Bookmarks));

    insta::assert_snapshot!(render_to_string(&layout, 100, 30));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filtering_narrows_the_bookmark_list() {
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    // Filtering is exercised against the Bookmarks list, so pin it first.
    sandbox.write_legacy_tab_order_config();
    let (mut layout, _sandbox) = make_layout(sandbox);
    assert_eq!(layout.content_tab(), Some(ContentTab::Bookmarks));

    // `apply_filter` is exactly what the real event loop calls each keystroke
    // (main.rs computes the focused panel's active filter and applies it). With
    // the bookmarks pane focused, this narrows the *list* to matching entries:
    // the snapshot's bookmarks pane shows only `src/config.rs` ("1 of 1").
    //
    // Note: `apply_filter` only calls `set_filter` on the panel; it does not
    // refresh the right-hand preview pane (that happens on selection change, not
    // on filter). So the preview still shows `src/main.rs` from layout init.
    // That stale-preview state is expected here and is what the snapshot captures.
    layout.apply_filter("config");

    insta::assert_snapshot!(render_to_string(&layout, 100, 30));
}

/// Terminal size the portrait snapshots render at: narrower than the `auto`
/// layout's portrait cutoff and tall enough to stack the columns, so the
/// default config picks the single-column layout with no config override.
const PORTRAIT_WIDTH: u16 = 80;
const PORTRAIT_HEIGHT: u16 = 40;

/// A sandbox with two resolvable bookmarks, Bookmarks pinned as the first
/// Content tab, for the portrait snapshots.
fn portrait_sandbox() -> Sandbox {
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    sandbox.write_legacy_tab_order_config();
    sandbox
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portrait_layout_stacks_lists_above_preview() {
    let (layout, _sandbox) = make_layout(portrait_sandbox());
    assert_eq!(layout.focus(), FocusArea::ContentPanel);
    assert_eq!(layout.content_tab(), Some(ContentTab::Bookmarks));

    // The framed search bar (unfocused, but never collapsed in portrait), the
    // Context and Filters panels squashed to title bars, the Bookmarks list
    // expanded, and the preview below the whole column.
    insta::assert_snapshot!(render_to_string(&layout, PORTRAIT_WIDTH, PORTRAIT_HEIGHT));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portrait_layout_expands_the_focused_context_panel() {
    let (mut layout, _sandbox) = make_layout(portrait_sandbox());
    layout.set_focus(FocusArea::ContextPanel);

    // Focus moving to Context swaps which section is expanded, but the search
    // bar stays framed and the column keeps its height, so the preview starts
    // on the same row as in `portrait_layout_stacks_lists_above_preview`.
    insta::assert_snapshot!(render_to_string(&layout, PORTRAIT_WIDTH, PORTRAIT_HEIGHT));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portrait_layout_shows_search_error_in_framed_bar() {
    let (mut layout, _sandbox) = make_layout(portrait_sandbox());
    assert_eq!(layout.focus(), FocusArea::ContentPanel);
    let request_id = layout.active_search_request;
    layout.handle_event(&Event::SearchError { request_id, msg: "index unavailable".into() });

    // The search bar isn't focused, yet in portrait it keeps its frame, so a
    // failed search still surfaces its error rather than hiding it behind a
    // collapsed title bar.
    let screen = render_to_string(&layout, PORTRAIT_WIDTH, PORTRAIT_HEIGHT);
    assert!(screen.contains("index unavailable"), "error shown:\n{screen}");
    insta::assert_snapshot!(screen);
}

// @lat: [[tests#Content Tab Order#Bookmark Search Targets Bookmarks Under A Reordered Layout]]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bookmark_search_targets_bookmarks_panel_under_reordered_tabs() {
    // Regression: with Collections displayed first (the shipped default), a
    // bookmark search must still land in the Bookmarks panel. Writing results to
    // display position 0 replaced the Collections list with bookmark rows and
    // then treated their ids as collection ids.
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    // Deliberately NOT pinning the legacy order: this exercises the default
    // (Collections-first) layout.
    let (mut layout, _sandbox, mut rx) = make_layout_with_rx(sandbox);
    assert_eq!(
        layout.content_tab(),
        Some(ContentTab::Collections),
        "sandbox should get the shipped Collections-first default"
    );

    // Select Bookmarks (display position 1 here, not 0) and search. The results
    // must be written to and selected on the Bookmarks panel; using display
    // position 0 would put the rows in Collections and select that tab instead.
    select_content_tab(&mut layout, ContentTab::Bookmarks);
    key_char(&mut layout, 's');
    type_str(&mut layout, "config");
    key_code(&mut layout, KeyCode::Enter);
    pump_pending_events(&mut layout, &mut rx).await;

    assert_eq!(
        layout.content_tab(),
        Some(ContentTab::Bookmarks),
        "the search must leave Bookmarks selected, not display position 0"
    );
    // Assert on the left list pane only: the right pane keeps a preview of the
    // previously selected bookmark, so a whole-screen match would be misleading.
    let filtered = left_pane_text(&layout, 100, 30);
    assert!(
        filtered.contains("config.rs") && !filtered.contains("main.rs"),
        "the Bookmarks panel should hold only the narrowed results; got:\n{filtered}"
    );

    // Collections must still render as empty after switching to it.
    //
    // Note this does not pin down *which* panel the search wrote to: the tab
    // switch runs `refresh_all_panels_preserving_search`, which rebuilds the
    // (non-search-active) Collections panel from the DB and would erase stray
    // rows before they could render. Asserting on panel contents directly would
    // need `left_pane` to be reachable from an integration test.
    select_content_tab(&mut layout, ContentTab::Collections);
    let collections = left_pane_text(&layout, 100, 30);
    assert!(
        !collections.contains("config.rs"),
        "the Collections list must not show bookmark rows; got:\n{collections}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_filter_survives_focus_regained() {
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    // These assertions are about the Bookmarks search results, so pin
    // Bookmarks as the opening tab.
    sandbox.write_legacy_tab_order_config();
    let (mut layout, _sandbox, mut rx) = make_layout_with_rx(sandbox);

    // Focus the search bar ('s'), type a query, and run it (Enter). The default
    // FTS mode searches synchronously and posts the results back through the
    // event channel, which `pump_pending_events` then applies.
    key_char(&mut layout, 's');
    type_str(&mut layout, "config");
    key_code(&mut layout, KeyCode::Enter);
    pump_pending_events(&mut layout, &mut rx).await;

    // The bookmark list is narrowed to the single match: only `src/config.rs`
    // shows and the full-list footer ("… of 2") is gone.
    let filtered = render_to_string(&layout, 100, 30);
    assert!(
        filtered.contains("config.rs") && !filtered.contains("of 2"),
        "search should narrow the bookmark list to the match; got:\n{filtered}"
    );

    // Switching to another app and back emits FocusGained, which refreshes the
    // panels from the DB. That used to silently drop the search while its text
    // stayed in the search bar. The search-active list is now preserved in place
    // (no full-list rebuild, so no flicker), so the filter must still hold.
    layout.handle_event(&Event::FocusGained);

    let after = render_to_string(&layout, 100, 30);
    assert!(
        after.contains("config.rs") && !after.contains("of 2"),
        "search filter should survive FocusGained (the full list must not return); got:\n{after}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_search_query_restores_full_list() {
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    // These assertions are about the Bookmarks search results, so pin
    // Bookmarks as the opening tab.
    sandbox.write_legacy_tab_order_config();
    let (mut layout, _sandbox, mut rx) = make_layout_with_rx(sandbox);

    // Focus the search bar, type a query, and run it. The list narrows to the
    // single match and the footer no longer shows "of 2".
    key_char(&mut layout, 's');
    type_str(&mut layout, "config");
    key_code(&mut layout, KeyCode::Enter);
    pump_pending_events(&mut layout, &mut rx).await;

    let filtered = render_to_string(&layout, 100, 30);
    assert!(
        filtered.contains("config.rs") && !filtered.contains("of 2"),
        "search should narrow the bookmark list to the match; got:\n{filtered}"
    );

    // apply_search_results moved focus to the ContentPanel, so re-focus the
    // search bar before clearing the query. Then backspace the entire query
    // ("config" = 6 chars) and press Enter. Previously this was a no-op
    // (execute_search returned early on an empty query), leaving the stale
    // filtered list. Now it restores the full list.
    key_char(&mut layout, 's');
    for _ in 0.."config".len() {
        key_code(&mut layout, KeyCode::Backspace);
    }
    key_code(&mut layout, KeyCode::Enter);

    let restored = render_to_string(&layout, 100, 30);
    assert!(
        restored.contains("of 2"),
        "empty-query Enter should restore the full list; got:\n{restored}"
    );
    assert!(
        restored.contains("main.rs") && restored.contains("config.rs"),
        "both bookmarks should be visible after restore; got:\n{restored}"
    );

    // Focus stays on the search bar so the user can type a new query.
    assert_eq!(layout.focus(), FocusArea::Search);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_bar_shows_esc_clear_hint() {
    let sandbox = Sandbox::with_bookmarks([sample_bookmark("bm-1", "fn main", "src/main.rs")]);
    sandbox.write_repo_file("src/main.rs", "fn main() {}\n");
    let (mut layout, _sandbox) = make_layout(sandbox);

    // Focus the search bar. The status bar (rendered outside the layout, by
    // the entry point) sources its keybindings from get_status_bindings, so
    // check that the Esc "Clear" hint is among the contextual bindings.
    key_char(&mut layout, 's');

    let bindings = layout.get_status_bindings();
    let has_esc_hint = bindings.iter().any(|b| b.key == "Esc" && b.description == "Clear");
    assert!(has_esc_hint, "search-focus bindings should include 'Esc: Clear'; got: {bindings:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_panel_help_labels_track_active_tab() {
    let sandbox = Sandbox::new();
    let (mut layout, _sandbox) = make_layout(sandbox);

    // An empty database starts focused on the Context panel's Repos tab.
    assert_eq!(layout.focus(), FocusArea::ContextPanel);

    // The help popup (get_help_bindings) and the status bar (get_status_bindings,
    // via the separate get_context_bindings path) must both track the active tab.
    let repos = layout.get_help_bindings();
    assert!(
        repos.contains(&("Enter", "Select repo")) && repos.contains(&("Space", "Toggle repo")),
        "Repos tab should describe repo actions; got: {repos:?}"
    );
    let repos_status = layout.get_status_bindings();
    assert!(
        repos_status.iter().any(|b| b.key == "Enter" && b.description == "Select"),
        "Repos status bar should carry the Enter Select action; got: {repos_status:?}"
    );
    assert!(
        repos_status.iter().any(|b| b.key == "+/-" && b.description == "Resize"),
        "Repos status bar should keep the resize binding; got: {repos_status:?}"
    );

    // `]` cycles the focused panel's tab: Repos -> Owners. Now Enter/Space filter
    // the repo list by owner, so the labels must say so.
    key_char(&mut layout, ']');
    let owners = layout.get_help_bindings();
    assert!(
        owners.contains(&("Enter", "Toggle owner")) && owners.contains(&("Space", "Toggle owner")),
        "Owners tab should describe owner actions; got: {owners:?}"
    );
    assert!(
        !owners.iter().any(|b| b.1 == "Select repo" || b.1 == "Toggle repo"),
        "Owners tab must not advertise repo actions; got: {owners:?}"
    );
    let owners_status = layout.get_status_bindings();
    // Space is the discoverable toggle affordance and must be visible on the bar.
    assert!(
        owners_status
            .iter()
            .any(|b| { b.key == "Space" && b.description == "Toggle owner" && b.priority > 0 }),
        "Owners status bar should show a visible Space toggle; got: {owners_status:?}"
    );
    assert!(
        !owners_status.iter().any(|b| b.description == "Select" || b.description == "Toggle repo"),
        "Owners status bar must not advertise repo actions; got: {owners_status:?}"
    );

    // `]` again: Owners -> Auth. The Auth tab is read-only, so neither key acts.
    key_char(&mut layout, ']');
    let auth = layout.get_help_bindings();
    assert!(
        !auth.iter().any(|b| b.0 == "Enter" || b.0 == "Space"),
        "Auth tab must not advertise Enter/Space bindings; got: {auth:?}"
    );

    // Resize bindings stay put regardless of tab.
    assert!(
        auth.contains(&("+", "Increase pane")) && auth.contains(&("_", "Decrease pane")),
        "Resize bindings should persist across tabs; got: {auth:?}"
    );
    let auth_status = layout.get_status_bindings();
    assert!(
        !auth_status.iter().any(|b| b.key == "Enter" || b.key == "Space"),
        "Auth status bar must not carry an Enter/Space action; got: {auth_status:?}"
    );
    assert!(
        auth_status.iter().any(|b| b.key == "+/-" && b.description == "Resize"),
        "Auth status bar should keep the resize binding; got: {auth_status:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_results_reconcile_with_db_on_focus_regained() {
    // Two bookmarks match a "config" path search; one of them will be deleted
    // out from under the TUI (as the CLI might while the terminal is unfocused).
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
        sample_bookmark("bm-3", "fn helper", "src/config_helper.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    sandbox.write_repo_file("src/config_helper.rs", "fn helper() {}\n");
    // These assertions are about the Bookmarks search results, so pin
    // Bookmarks as the opening tab.
    sandbox.write_legacy_tab_order_config();
    let (mut layout, sandbox, mut rx) = make_layout_with_rx(sandbox);

    // Run the search; both config paths match (FTS matches on file_path).
    key_char(&mut layout, 's');
    type_str(&mut layout, "config");
    key_code(&mut layout, KeyCode::Enter);
    pump_pending_events(&mut layout, &mut rx).await;

    let filtered = render_to_string(&layout, 100, 30);
    assert!(
        filtered.contains("config.rs") && filtered.contains("config_helper.rs"),
        "both config bookmarks should show before the deletion; got:\n{filtered}"
    );

    // Delete one match while the TUI is "unfocused", then regain focus. The
    // preserved rows still list the deleted bookmark, but the refocus reconcile
    // prunes rows whose bookmark no longer exists in the DB, so the stale row
    // disappears in place instead of lingering until the next full refresh.
    assert!(sandbox.db.delete_bookmark("bm-3").expect("delete bookmark"));
    layout.handle_event(&Event::FocusGained);

    let after = render_to_string(&layout, 100, 30);
    assert!(
        after.contains("config.rs") && !after.contains("config_helper.rs"),
        "the deleted bookmark should be reconciled away after refocus; got:\n{after}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_reconcile_prunes_results_on_an_inactive_tab() {
    // Regression for the case where a search-active panel is not the tab shown
    // at refocus: reconcile must target the panel that owns the search results,
    // not only the selected tab.
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
        sample_bookmark("bm-3", "fn helper", "src/config_helper.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    sandbox.write_repo_file("src/config_helper.rs", "fn helper() {}\n");
    let (mut layout, sandbox, mut rx) = make_layout_with_rx(sandbox);

    // The search must run against Bookmarks, so select that tab first rather
    // than relying on it being the one the TUI opens on.
    select_content_tab(&mut layout, ContentTab::Bookmarks);

    // Search bookmarks (both config paths match), which leaves focus on the
    // Content panel with the Bookmarks tab narrowed.
    key_char(&mut layout, 's');
    type_str(&mut layout, "config");
    key_code(&mut layout, KeyCode::Enter);
    pump_pending_events(&mut layout, &mut rx).await;

    // Switch to the Collections tab: the narrowed Bookmarks panel is now hidden
    // but still search-active.
    select_content_tab(&mut layout, ContentTab::Collections);

    // Delete one bookmark match while unfocused, regain focus, then switch back
    // to the (previously hidden) Bookmarks tab. The stale row must be gone: the
    // reconcile prunes the search-active Bookmarks panel even though Collections
    // was the selected tab when focus returned.
    assert!(sandbox.db.delete_bookmark("bm-3").expect("delete bookmark"));
    layout.handle_event(&Event::FocusGained);
    select_content_tab(&mut layout, ContentTab::Bookmarks);

    let after = render_to_string(&layout, 100, 30);
    assert!(
        after.contains("config.rs") && !after.contains("config_helper.rs"),
        "the deleted bookmark should be pruned even though its tab was hidden at refocus; got:\n{after}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_reconcile_drops_rows_that_no_longer_match() {
    // A preserved row whose bookmark still exists (same id) but was edited to no
    // longer match the query must drop out after refocus. This needs a real
    // re-run of the search, not just an existence check on the row's id.
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    // These assertions are about the Bookmarks search results, so pin
    // Bookmarks as the opening tab.
    sandbox.write_legacy_tab_order_config();
    let (mut layout, sandbox, mut rx) = make_layout_with_rx(sandbox);

    key_char(&mut layout, 's');
    type_str(&mut layout, "config");
    key_code(&mut layout, KeyCode::Enter);
    pump_pending_events(&mut layout, &mut rx).await;

    let filtered = render_to_string(&layout, 100, 30);
    assert!(filtered.contains("config.rs"), "search should show the match; got:\n{filtered}");

    // "Rename" bm-2's path so it no longer matches "config" (same id, new path),
    // as an edit through the CLI might, then regain focus. The row's id still
    // exists, so a delete-only reconcile would keep it — but re-running the FTS
    // search finds no match, so the stale row must disappear.
    assert!(sandbox.db.delete_bookmark("bm-2").expect("delete bookmark"));
    sandbox
        .db
        .insert_bookmark(&sample_bookmark("bm-2", "struct Config", "src/settings.rs"))
        .expect("reinsert renamed bookmark");
    layout.handle_event(&Event::FocusGained);

    let after = render_to_string(&layout, 100, 30);
    assert!(
        !after.contains("config.rs"),
        "a row that no longer matches the query should be reconciled away; got:\n{after}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_semantic_search_preserves_relevance_order() {
    // Regression: semantic search ranks collections by distance and returns
    // them pre-ordered. The Collections panel is built with `.sort(DateNewest)`,
    // so applying results through the normal `set_items` path re-sorted them by
    // date — destroying the ranking and making every query look identical.
    // Injecting reordered results (reverse of date order) and checking the panel
    // keeps that order exercises apply_collection_search_results -> set_search_items
    // end to end, without loading the embedding model.
    use codemark_core::engine::bookmark::{Collection, Visibility};
    let mk = |id: &str, name: &str, created_at: &str| Collection {
        id: id.to_string(),
        name: name.to_string(),
        description: None,
        visibility: Visibility::Private,
        created_at: created_at.to_string(),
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
    };

    let sandbox = Sandbox::with_bookmarks([sample_bookmark("bm-1", "fn main", "src/main.rs")]);
    sandbox.write_repo_file("src/main.rs", "fn main() {}\n");
    // Three collections with strictly decreasing created_at, so a DateNewest
    // sort would order them Alpha, Bravo, Charlie — the opposite of the
    // injected (relevance) order below.
    sandbox.db.insert_collection(&mk("c-new", "Alpha", "2026-01-01T00:00:00Z")).unwrap();
    sandbox.db.insert_collection(&mk("c-mid", "Bravo", "2025-01-01T00:00:00Z")).unwrap();
    sandbox.db.insert_collection(&mk("c-old", "Charlie", "2024-01-01T00:00:00Z")).unwrap();
    let (mut layout, _sandbox) = make_layout(sandbox);

    // Seeded content focuses the Content panel. Move to Collections.
    assert_eq!(layout.focus(), FocusArea::ContentPanel);
    select_content_tab(&mut layout, ContentTab::Collections);

    // Simulate a semantic search ranking: deliver the oldest collection first,
    // the newest last (the reverse of DateNewest order). request_id 0 matches
    // the initial active_search_request, satisfying the stale-result guard.
    let hit = |id: &str, name: &str, created: &str| codemark_tui::event::CollectionHit {
        repo_name: String::new(),
        repo_root: String::new(),
        collection: mk(id, name, created),
        count: 0,
    };
    layout.handle_event(&Event::CollectionSearchResults {
        request_id: 0,
        hits: vec![
            hit("c-old", "Charlie", "2024-01-01T00:00:00Z"),
            hit("c-mid", "Bravo", "2025-01-01T00:00:00Z"),
            hit("c-new", "Alpha", "2026-01-01T00:00:00Z"),
        ],
    });

    let rendered = render_to_string(&layout, 100, 30);
    let charlie_line = rendered.lines().position(|l| l.contains("Charlie"));
    let alpha_line = rendered.lines().position(|l| l.contains("Alpha"));
    assert!(
        matches!((charlie_line, alpha_line), (Some(c), Some(a)) if c < a),
        "semantic ranking must be preserved: expected Charlie above Alpha, \
         got Charlie at {charlie_line:?}, Alpha at {alpha_line:?}:\n{rendered}"
    );
}

/// Build a minimal private collection with the given id/name for seeding.
fn sample_collection(id: &str, name: &str) -> codemark_core::engine::bookmark::Collection {
    use codemark_core::engine::bookmark::{Collection, Visibility};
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enter_on_focused_collection_overview_opens_the_bookmarks_flow() {
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    sandbox.db.insert_collection(&sample_collection("col-1", "MyTour")).expect("seed collection");
    sandbox
        .db
        .add_to_collection("col-1", &["bm-1".to_string(), "bm-2".to_string()])
        .expect("populate collection");
    let (mut layout, _sandbox) = make_layout(sandbox);

    // Seeded content => focus starts on Content panel (Bookmarks). Move to the
    // Collections tab, which renders the collection overview in the right pane.
    assert_eq!(layout.focus(), FocusArea::ContentPanel);
    select_content_tab(&mut layout, ContentTab::Collections);

    // Focus the right pane (pane 4) so keys route to the overview markdown panel,
    // matching the reported scenario. The overview is shown before Enter.
    key_char(&mut layout, '4');
    assert_eq!(layout.focus(), FocusArea::Main);
    let before = render_to_string(&layout, 140, 40);
    assert!(
        before.contains("Overview"),
        "the collection overview should be shown before Enter; got:\n{before}"
    );

    // Enter on the focused overview must open the per-step bookmarks flow, the
    // same as Enter on the Collections list. The overview title is replaced by
    // the step preview (file header + code), and the pager appears for 2 steps.
    key_code(&mut layout, KeyCode::Enter);
    let after = render_to_string(&layout, 140, 40);
    assert!(
        !after.contains("Overview"),
        "Enter should leave the overview and enter the bookmarks flow; got:\n{after}"
    );
    assert!(
        after.contains("fn main"),
        "the first step's code should render after entering; got:\n{after}"
    );
}

/// A collection's preview-border health label must follow the worst *live*
/// status of its bookmarks, not the persisted snapshot — otherwise a collection
/// whose code has drifted keeps showing "Exact" while its bookmarks show
/// "Drifted"/"Unmatched".
///
/// `make_layout` drops the event receiver, so the background live-health task
/// spawned in `BrowserLayout::new` can't deliver and the cache stays empty.
/// That lets us drive a `CollectionHealthBatch` by hand and assert the
/// persisted→live transition deterministically.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_overview_label_reflects_live_bookmark_health() {
    let sandbox = Sandbox::with_bookmarks([sample_bookmark("bm-1", "fn login", "src/auth.rs")]);
    // Source present and matching so the seeded resolution is Active.
    sandbox.write_repo_file("src/auth.rs", "fn login() -> bool { true }\n");
    sandbox
        .db
        .insert_collection(&sample_collection("col-1", "auth-flow"))
        .expect("seed collection");
    sandbox.db.add_to_collection("col-1", &["bm-1".to_string()]).expect("populate collection");
    // Persisted collection health = Active (worst of the bookmark resolutions),
    // so without a live batch the overview label is "Exact".
    sandbox.db.recompute_collection_health("col-1").expect("recompute health");
    // The batch must be tagged with the focus repo's root so the overview
    // lookup (keyed by (repo_root, id)) finds it.
    let repo_root = sandbox.repo_root().to_string_lossy().to_string();
    let (mut layout, _sandbox) = make_layout(sandbox);

    assert_eq!(layout.focus(), FocusArea::ContentPanel);
    select_content_tab(&mut layout, ContentTab::Collections); // renders the overview

    let persisted = render_to_string(&layout, 140, 40);
    assert!(
        persisted.contains("Exact"),
        "overview should show the persisted (Active) label before any live batch; got:\n{persisted}"
    );

    // The background task reports the bookmark has drifted on disk. generation
    // is 0 for a fresh layout (no FocusGained has bumped health_generation).
    layout.handle_event(&Event::CollectionHealthBatch {
        generation: 0,
        repo_root: Some(repo_root.clone()),
        batch: vec![("col-1".to_string(), Some(codemark_tui::HealthStatus::Drifted))],
    });
    let live = render_to_string(&layout, 140, 40);
    assert!(
        live.contains("Drifted") && !live.contains("Exact"),
        "overview label should follow the worst live bookmark status, not the persisted snapshot; got:\n{live}"
    );

    // The collection's last bookmark is removed/archived, so the background pass
    // reports None. The cached Drifted must not linger — the overview label
    // clears (and the dot would go gray).
    layout.handle_event(&Event::CollectionHealthBatch {
        generation: 0,
        repo_root: Some(repo_root),
        batch: vec![("col-1".to_string(), None)],
    });
    let emptied = render_to_string(&layout, 140, 40);
    assert!(
        !emptied.contains("Drifted"),
        "an empty collection must not retain a stale cached status; got:\n{emptied}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_archived_collection_shows_no_live_health_label() {
    let sandbox = Sandbox::new();
    // The function is present, so without the archived filter the bookmark would
    // resolve live to Exact — but the bookmark is archived, so the collection has
    // no live bookmarks and must show no health label.
    sandbox.write_repo_file("src/auth.rs", "fn login() -> bool { true }\n");
    let mut bm = sample_bookmark("bm-arch", "fn login", "src/auth.rs");
    bm.health = BookmarkHealth::Archived;
    sandbox.db.insert_bookmark(&bm).expect("seed archived bookmark");
    sandbox
        .db
        .insert_collection(&sample_collection("col-arch", "arch-only"))
        .expect("seed collection");
    sandbox
        .db
        .add_to_collection("col-arch", &["bm-arch".to_string()])
        .expect("populate collection");
    let (mut layout, _sandbox, mut rx) = make_layout_with_rx(sandbox);

    // Let the background collection-health task run: it filters archived
    // bookmarks, so the only collection emits None and clears to Unknown.
    pump_pending_events(&mut layout, &mut rx).await;
    pump_pending_events(&mut layout, &mut rx).await;

    select_content_tab(&mut layout, ContentTab::Collections); // shows col-arch overview
    let rendered = render_to_string(&layout, 140, 40);
    assert!(
        !rendered.contains("Exact"),
        "an all-archived collection must not show a live health label; got:\n{rendered}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_tour_overview_survives_a_panel_refresh() {
    use codemark_core::sync::RemoteTourSummary;

    let sandbox = Sandbox::with_bookmarks([sample_bookmark("bm-1", "fn main", "src/main.rs")]);
    sandbox.write_repo_file("src/main.rs", "fn main() {}\n");
    // Logged-in so the Tours tab is visible/selectable.
    sandbox.write_logged_in_config();
    let (mut layout, _sandbox) = make_layout(sandbox);

    // Seeded bookmark => focus starts on Content panel. Cycle to the Tours tab.
    assert_eq!(layout.focus(), FocusArea::ContentPanel);
    select_content_tab(&mut layout, ContentTab::Tours);

    // Deliver a remote tour for the unscoped (no active repos) fetch. The default
    // `pending_remote_repos` is `None`, so a `None` scope is accepted.
    let tour = RemoteTourSummary {
        tour_id: "tour-xyz".to_string(),
        title: "RemoteOnboarding".to_string(),
        repo_url: Some("https://github.com/acme/widgets".to_string()),
        author: Some("octocat".to_string()),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
    };
    layout.handle_event(&Event::RemoteToursLoaded(vec![tour], None));

    // The remote tour overview should render in the right pane.
    let before = render_to_string(&layout, 140, 40);
    assert!(
        before.contains("RemoteOnboarding"),
        "remote tour overview should render after load; got:\n{before}"
    );

    // A panel refresh (pull/sync/db-switch/etc.) must not drop the remote preview.
    layout.refresh_all_panels();
    let after = render_to_string(&layout, 140, 40);
    assert!(
        after.contains("RemoteOnboarding"),
        "remote tour overview should survive refresh_all_panels; got:\n{after}"
    );
}

/// Render the layout into a `TestBackend` and return the raw buffer.
fn render_to_buffer(layout: &BrowserLayout, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    codemark_tui::selection::begin_frame();
    terminal.draw(|f| layout.render(f.area(), f.buffer_mut())).expect("draw");
    terminal.backend().buffer().clone()
}

/// The screen position of the first occurrence of `needle` (all cells
/// single-width on the rows these tests search).
fn find_on_screen(buf: &ratatui::buffer::Buffer, needle: &str) -> (u16, u16) {
    for y in 0..buf.area.height {
        let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        if let Some(byte) = row.find(needle) {
            return (row[..byte].chars().count() as u16, y);
        }
    }
    panic!("{needle:?} not on screen");
}

/// Drive the real selector through press → drag → release over `buf`.
fn drag_select(buf: &ratatui::buffer::Buffer, from: (u16, u16), to: (u16, u16)) -> Option<String> {
    use codemark_tui::selection::{MouseOutcome, MouseSelector};
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let ev = |kind, (column, row): (u16, u16)| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let mut selector = MouseSelector::new();
    selector.handle(&ev(MouseEventKind::Down(MouseButton::Left), from), buf);
    selector.handle(&ev(MouseEventKind::Drag(MouseButton::Left), to), buf);
    match selector.handle(&ev(MouseEventKind::Up(MouseButton::Left), to), buf) {
        MouseOutcome::Copy(text) => Some(text),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mouse_drag_selects_text_within_one_pane() {
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    sandbox.write_legacy_tab_order_config();
    let (layout, _sandbox) = make_layout(sandbox);
    let buf = render_to_buffer(&layout, 100, 30);

    // Two list rows, dragging far past the pane's right edge: the copy stays
    // inside the Bookmarks box and loses only the shared indentation.
    let (x, y) = find_on_screen(&buf, "● src/main.rs");
    assert_eq!(
        drag_select(&buf, (x, y), (99, y + 1)).as_deref(),
        Some("● src/main.rs fn main orphan\n● ../config.rs struct Config orphan")
    );

    // A single word in the code preview comes back bare.
    let (x, y) = find_on_screen(&buf, "println");
    assert_eq!(drag_select(&buf, (x, y), (x + 6, y)).as_deref(), Some("println"));

    // Whole rows of code, dragged from the pane's left edge (over the line
    // number gutter) to its right edge, copy only the code.
    let (_, first) = find_on_screen(&buf, "fn main() {");
    let left = (0..buf.area.width).find(|&x| buf[(x, first)].symbol() == "│").unwrap() + 1;
    assert_eq!(
        drag_select(&buf, (left, first), (99, first + 2)).as_deref(),
        Some("fn main() {\n    println!(\"hi\");\n}")
    );
}

/// The Tags tab lists every tag with how many of the active tab's items use
/// it; a tag nothing uses yet is still listed (dimmed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tags_tab_lists_usage_counts_and_unused_tags() {
    use codemark_core::engine::bookmark::Tag;
    let sandbox = Sandbox::with_bookmarks([
        sample_bookmark("bm-1", "fn main", "src/main.rs"),
        sample_bookmark("bm-2", "struct Config", "src/config.rs"),
    ]);
    sandbox.write_repo_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    sandbox.write_repo_file("src/config.rs", "struct Config {\n    name: String,\n}\n");
    for (bookmark_id, tag) in [("bm-1", "Auth"), ("bm-2", "auth"), ("bm-2", "config")] {
        sandbox
            .db
            .insert_tag(&Tag {
                bookmark_id: bookmark_id.into(),
                tag: tag.into(),
                added_at: "2026-01-01T00:00:00Z".into(),
                added_by: None,
            })
            .expect("seed tag");
    }
    sandbox.db.create_tag("needs-review", None).expect("create unused tag");
    sandbox.write_legacy_tab_order_config();
    let (mut layout, _sandbox) = make_layout(sandbox);
    assert_eq!(layout.content_tab(), Some(ContentTab::Bookmarks));

    key_char(&mut layout, '2');
    assert_eq!(layout.focus(), FocusArea::FiltersPanel);

    insta::assert_snapshot!(left_pane_text(&layout, 100, 30));
}
