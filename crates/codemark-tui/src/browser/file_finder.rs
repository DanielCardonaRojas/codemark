//! Bookmark creation mode: find a tracked file, preview it, bookmark code in
//! it.
//!
//! `f` swaps the left pane into [`LeftMode::CreateBookmark`]: the search bar
//! becomes a live fuzzy filter over every file in the checked repos' git
//! indexes, the Tags/Branches panel goes away and the Files list takes the
//! Content panel's place. Moving through the list previews each file (read
//! off the UI thread, debounced like bookmark previews). In the preview, `m`
//! bookmarks the visual selection, or the function or type around the cursor,
//! in the repo the file belongs to, then leaves the mode on the new bookmark.
//! `Esc` steps back: preview, then search bar, then out of the mode with
//! browse mode as it was.
//!
//! [`LeftMode::CreateBookmark`]: super::left_pane::LeftMode::CreateBookmark

use super::left_pane::LeftMode;
use super::right_pane::ActiveSnapshot;
use super::{BrowserLayout, ContentTab, FocusArea, LeftPaneSize, TabContent};
use crate::component::{Component, PanelItem};
use crate::event::Event;
use codemark_core::parser::languages::Language;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::path::Path;

/// The most rows the Files list holds at once. Ranking covers every file;
/// only the best matches are turned into list rows, so typing stays cheap in
/// a large monorepo.
const MAX_ROWS_SHOWN: usize = 1000;

/// The largest file the preview loads. Bigger tracked files (datasets,
/// generated code) would be read, copied and highlighted on the UI thread.
const MAX_PREVIEW_BYTES: u64 = 1024 * 1024;

/// How much of a file is checked for a NUL byte to call it binary (as git
/// does).
const BINARY_SNIFF_BYTES: usize = 8000;

/// Files the finder never lists: nothing in them can be bookmarked (binary
/// formats), or nobody would (lockfiles, codemark's own database). Matched
/// like `[tui] finder_exclude` patterns, which add to this list: case
/// insensitive, and a pattern without a `/` at any depth.
const DEFAULT_EXCLUDES: &[&str] = &[
    // Images
    "*.png",
    "*.jpg",
    "*.jpeg",
    "*.gif",
    "*.bmp",
    "*.ico",
    "*.icns",
    "*.webp",
    "*.tif",
    "*.tiff",
    "*.psd",
    "*.heic",
    "*.avif",
    // Fonts
    "*.ttf",
    "*.otf",
    "*.woff",
    "*.woff2",
    "*.eot",
    // Audio and video
    "*.mp3",
    "*.wav",
    "*.flac",
    "*.ogg",
    "*.m4a",
    "*.mp4",
    "*.mov",
    "*.avi",
    "*.mkv",
    "*.webm",
    // Archives
    "*.zip",
    "*.tar",
    "*.gz",
    "*.tgz",
    "*.bz2",
    "*.xz",
    "*.7z",
    "*.rar",
    "*.jar",
    "*.war",
    // Office documents
    "*.pdf",
    "*.doc",
    "*.docx",
    "*.xls",
    "*.xlsx",
    "*.ppt",
    "*.pptx",
    "*.key",
    "*.numbers",
    "*.pages",
    // Compiled code
    "*.exe",
    "*.dll",
    "*.so",
    "*.dylib",
    "*.a",
    "*.o",
    "*.obj",
    "*.lib",
    "*.class",
    "*.pyc",
    "*.pyo",
    "*.wasm",
    "*.bin",
    // Databases
    "*.db",
    "*.db-shm",
    "*.db-wal",
    "*.sqlite",
    "*.sqlite3",
    // Lockfiles
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "Gemfile.lock",
    "poetry.lock",
    "composer.lock",
    "Podfile.lock",
    "pubspec.lock",
    "go.sum",
    // Editors and tools
    ".DS_Store",
    ".codemark/**",
];

/// Compile the built-in exclusions plus `extra` (from the config). A pattern
/// that isn't a valid glob is logged and skipped.
fn exclusions(extra: &[String]) -> globset::GlobSet {
    let mut set = globset::GlobSetBuilder::new();
    let patterns = DEFAULT_EXCLUDES.iter().copied().chain(extra.iter().map(String::as_str));
    for pattern in patterns {
        let trimmed = pattern.trim().trim_start_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        // gitignore-style: a trailing `/` names a directory (everything in
        // it), no `/` means "at any depth", any other `/` anchors to the root.
        let anchored = if let Some(dir) = trimmed.strip_suffix('/') {
            if dir.contains('/') || pattern.trim().starts_with('/') {
                format!("{dir}/**")
            } else {
                format!("**/{dir}/**")
            }
        } else if pattern.trim().contains('/') {
            trimmed.to_string()
        } else {
            format!("**/{trimmed}")
        };
        match globset::GlobBuilder::new(&anchored)
            .case_insensitive(true)
            .literal_separator(true)
            .build()
        {
            Ok(glob) => {
                set.add(glob);
            }
            Err(e) => {
                tracing::warn!(target: "codemark::finder", %pattern, error = %e, "ignoring an invalid finder_exclude pattern");
            }
        }
    }
    set.build().unwrap_or_else(|e| {
        tracing::warn!(target: "codemark::finder", error = %e, "finder exclusions failed to compile; listing every file");
        globset::GlobSet::empty()
    })
}

/// Whether codemark can parse a file, which a bookmark needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrammarStatus {
    /// A built-in or installed grammar handles its extension.
    Installed,
    /// No installed grammar does. `language` names the registry grammar that
    /// would, when the cached registry index lists the extension.
    Missing { language: Option<String> },
}

/// One file the finder lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinderRow {
    /// Root of the repo the file is tracked in (a workspace key).
    pub repo_root: String,
    /// The working tree the file is read from: the checkout the TUI was
    /// started in when it is one of this repo's (a linked worktree, or a
    /// worktree of a bare clone, whose `repo_root` has no files), else
    /// `repo_root`. See [`codemark_core::git::files::checkout_root`].
    pub checkout: String,
    /// Repo-relative path.
    pub path: String,
    /// Whether it can be bookmarked.
    pub grammar: GrammarStatus,
}

impl FinderRow {
    /// The file's extension, without the dot (empty when it has none).
    fn extension(&self) -> &str {
        Path::new(&self.path).extension().and_then(|e| e.to_str()).unwrap_or("")
    }
}

/// What reading a finder file produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileContent {
    /// UTF-8 text, as the preview shows it.
    Text(String),
    /// Tracked, but gone from the working tree.
    NotFound,
    /// A NUL byte, or not UTF-8.
    Binary,
    /// Over [`MAX_PREVIEW_BYTES`] (its size in bytes): not loaded.
    TooLarge(u64),
    /// Any other read error.
    Unreadable(String),
}

/// A file read for the preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinderFile {
    pub row: FinderRow,
    pub content: FileContent,
    /// The file as of the read, for `m` to tell it changed since.
    pub stamp: Option<FileStamp>,
}

/// What `stat` says of a file: enough to tell it was written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        Self { len: meta.len(), modified: meta.modified().ok() }
    }
}

/// Bookmark creation mode's state, present while the mode is on.
pub(super) struct FinderState {
    /// Id of the listing being waited for; others are dropped.
    generation: u64,
    /// Every tracked file across the checked repos.
    rows: Vec<FinderRow>,
    /// Whether the listing is still running.
    indexing: bool,
    /// The query the list was last ranked for.
    applied_query: String,
    /// `(repo_root, path)` of the selected row, kept across re-ranks.
    selected: Option<(String, String)>,
    /// A preview waiting for the selection to settle: the row and the tick
    /// it fires on.
    pending_preview: Option<(FinderRow, usize)>,
    /// Id of the preview read being waited for; others are dropped.
    preview_request: u64,
    /// The file the preview shows.
    file: Option<FinderFile>,
    /// What to restore on leaving the mode.
    saved: SavedBrowse,
    matcher: nucleo_matcher::Matcher,
}

/// What browse mode showed when creation mode started.
struct SavedBrowse {
    focus: FocusArea,
    sizes: PaneSizes,
    right: ActiveSnapshot,
}

/// The `+`/`-` pane sizes. Focusing the search bar resets the preview's.
#[derive(Clone, Copy)]
struct PaneSizes {
    left: LeftPaneSize,
    right: super::RightPaneSize,
    details: super::DetailsPaneSize,
}

/// Indices into `rows` of the files matching `query`, best first, at most
/// [`MAX_ROWS_SHOWN`]. An empty query keeps every file in path order. With
/// `multi_repo`, the repo name is matched too (`codemark/src/lib.rs`), so
/// typing a repo's name narrows to it.
fn rank(
    rows: &[FinderRow],
    query: &str,
    multi_repo: bool,
    matcher: &mut nucleo_matcher::Matcher,
) -> Vec<usize> {
    use nucleo_matcher::Utf32Str;
    use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};

    let haystack = |row: &FinderRow| {
        if multi_repo {
            format!("{}/{}", repo_name(&row.repo_root), row.path)
        } else {
            row.path.clone()
        }
    };
    if query.trim().is_empty() {
        return (0..rows.len().min(MAX_ROWS_SHOWN)).collect();
    }
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, usize)> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let text = haystack(row);
            pattern.score(Utf32Str::new(&text, &mut buf), matcher).map(|score| (score, i))
        })
        .collect();
    // Best score first; among equals the shorter path, then path order.
    scored.sort_by(|(sa, a), (sb, b)| {
        sb.cmp(sa)
            .then(rows[*a].path.len().cmp(&rows[*b].path.len()))
            .then(rows[*a].path.cmp(&rows[*b].path))
    });
    scored.into_iter().take(MAX_ROWS_SHOWN).map(|(_, i)| i).collect()
}

/// Char indices into `row.path` of the characters `query` matched, sorted, for
/// highlighting the Files list row. With `multi_repo` the repo-name prefix is
/// matched as in [`rank`], but only indices landing in the path are kept.
fn path_match_indices(
    row: &FinderRow,
    query: &str,
    multi_repo: bool,
    matcher: &mut nucleo_matcher::Matcher,
) -> Vec<u32> {
    use nucleo_matcher::Utf32Str;
    use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};

    if query.trim().is_empty() {
        return Vec::new();
    }
    let prefix = if multi_repo { format!("{}/", repo_name(&row.repo_root)) } else { String::new() };
    let text = format!("{prefix}{}", row.path);
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    // One haystack slot per `char`, so the indices are the char indices the
    // row renders with. `Utf32Str::new` folds each grapheme into one slot
    // (or keeps raw bytes when every grapheme starts with ASCII), which
    // would shift highlights past decomposed Unicode like `e\u{301}`.
    let chars: Vec<char> = text.chars().collect();
    let haystack =
        if text.is_ascii() { Utf32Str::Ascii(text.as_bytes()) } else { Utf32Str::Unicode(&chars) };
    let mut indices = Vec::new();
    pattern.indices(haystack, matcher, &mut indices);
    // Atoms push their indices one after another, so they can repeat.
    indices.sort_unstable();
    indices.dedup();
    let skip = prefix.chars().count() as u32;
    indices.into_iter().filter(|&i| i >= skip).map(|i| i - skip).collect()
}

/// A repo's display name: the last component of its root.
fn repo_name(root: &str) -> String {
    super::tabbed_panel::repo_display_name(Path::new(root))
}

/// The Files list row for `row`. `index` (into the finder's rows) is the
/// row's user data.
fn file_item(row: &FinderRow, index: usize, multi_repo: bool) -> PanelItem {
    let mut item =
        PanelItem::new(&row.path).compressible_path().no_health().user_data(index.to_string());
    item = item.repo(repo_name(&row.repo_root), row.repo_root.clone());
    if multi_repo {
        item = item.metadata(repo_name(&row.repo_root));
    }
    if let GrammarStatus::Missing { language } = &row.grammar {
        item = item.secondary_text(match language {
            Some(language) => format!("no {language} grammar"),
            None => "no grammar".to_string(),
        });
    }
    item
}

/// The line the preview shows above the code: the path, with the repo name
/// when several repos are checked.
fn file_header(file: &FinderFile, multi_repo: bool) -> String {
    let row = &file.row;
    let name = if multi_repo {
        format!("{} › {}", repo_name(&row.repo_root), row.path)
    } else {
        row.path.clone()
    };
    // With no Details pane in the mode, what can't be bookmarked shows here.
    match blocker(file) {
        Some(why) => format!("{name} · {why}"),
        None => name,
    }
}

/// What can't be bookmarked about `file`, if anything: the message for the
/// preview's header and the `m` toast.
fn blocker(file: &FinderFile) -> Option<String> {
    match &file.content {
        FileContent::NotFound => {
            return Some("This file is tracked but no longer on disk.".to_string());
        }
        FileContent::Binary => return Some("Binary file: nothing to bookmark.".to_string()),
        FileContent::TooLarge(size) => {
            return Some(format!(
                "Too large to preview ({} KiB; the limit is {} KiB).",
                size / 1024,
                MAX_PREVIEW_BYTES / 1024
            ));
        }
        FileContent::Unreadable(why) => return Some(format!("Can't read this file: {why}")),
        FileContent::Text(_) => {}
    }
    match &file.row.grammar {
        GrammarStatus::Installed => None,
        GrammarStatus::Missing { language: Some(language) } => Some(format!(
            "No {language} grammar installed — press `I` to install it, then bookmark this file."
        )),
        GrammarStatus::Missing { language: None } => {
            let ext = file.row.extension();
            let what = if ext.is_empty() { "this file".to_string() } else { format!("`.{ext}`") };
            Some(format!(
                "No grammar for {what}. To add one by hand, see `codemark languages add --help`."
            ))
        }
    }
}

/// Whether `path` may be opened for the preview: it must resolve (through
/// any symlink) to a regular file inside `repo_root`. Checked before the open
/// because opening a FIFO blocks until a writer appears; the open re-checks
/// the type, so a swap in between still can't be read unbounded.
fn check_target(repo_root: &Path, path: &Path) -> Result<(), FileContent> {
    let unreadable = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::NotFound {
            FileContent::NotFound
        } else {
            FileContent::Unreadable(e.to_string())
        }
    };
    let target = std::fs::canonicalize(path).map_err(unreadable)?;
    let root = std::fs::canonicalize(repo_root).map_err(unreadable)?;
    if !target.starts_with(&root) {
        return Err(FileContent::Unreadable("it points outside the repository".to_string()));
    }
    match std::fs::metadata(&target) {
        Err(e) => Err(unreadable(e)),
        Ok(meta) if !meta.is_file() => {
            Err(FileContent::Unreadable("not a regular file".to_string()))
        }
        Ok(_) => Ok(()),
    }
}

/// Read `row` for the preview (on a background thread).
fn read_file(row: FinderRow) -> FinderFile {
    use std::io::Read;
    let path = Path::new(&row.checkout).join(&row.path);
    let mut stamp = None;
    let content = match check_target(Path::new(&row.checkout), &path) {
        Err(content) => content,
        Ok(()) => match std::fs::File::open(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => FileContent::NotFound,
            Err(e) => FileContent::Unreadable(e.to_string()),
            Ok(file) => match file.metadata() {
                Err(e) => FileContent::Unreadable(e.to_string()),
                // A device or FIFO (a tracked symlink to `/dev/zero`, say) may
                // never end.
                Ok(meta) if !meta.is_file() => {
                    FileContent::Unreadable("not a regular file".to_string())
                }
                Ok(meta) if meta.len() > MAX_PREVIEW_BYTES => FileContent::TooLarge(meta.len()),
                Ok(meta) => {
                    stamp = Some(FileStamp::of(&meta));
                    // Bounded too: the file may grow after the size check.
                    let mut bytes = Vec::new();
                    match file.take(MAX_PREVIEW_BYTES + 1).read_to_end(&mut bytes) {
                        Err(e) => FileContent::Unreadable(e.to_string()),
                        Ok(_) if bytes.len() as u64 > MAX_PREVIEW_BYTES => {
                            FileContent::TooLarge(bytes.len() as u64)
                        }
                        Ok(_) if bytes.iter().take(BINARY_SNIFF_BYTES).any(|&b| b == 0) => {
                            FileContent::Binary
                        }
                        Ok(_) => match String::from_utf8(bytes) {
                            Ok(text) => FileContent::Text(text),
                            Err(_) => FileContent::Binary,
                        },
                    }
                }
            },
        },
    };
    FinderFile { row, content, stamp }
}

/// List the tracked files of every repo in `roots` (on a background thread),
/// leaving out the built-in exclusions and each repo's `[tui]
/// finder_exclude` patterns (global config plus its own). Each repo is read
/// from the checkout `cwd` is in when it is one of the repo's (see
/// [`codemark_core::git::files::checkout_root`]). A repo whose index can't
/// be read is skipped.
fn index_files(
    roots: &[String],
    cwd: Option<&Path>,
    registry: Option<&codemark_core::grammar::registry_source::RegistryIndex>,
) -> Vec<FinderRow> {
    let mut rows = Vec::new();
    for root in roots {
        let checkout = codemark_core::git::files::checkout_root(Path::new(root), cwd);
        let files = match codemark_core::git::files::tracked_files(&checkout) {
            Ok(files) => files,
            Err(e) => {
                tracing::warn!(target: "codemark::finder", %root, checkout = %checkout.display(), error = %e, "skipping a repo whose files can't be listed");
                continue;
            }
        };
        let checkout = checkout.to_string_lossy().to_string();
        let excludes = exclusions(&codemark_core::config::Config::finder_excludes(
            &Path::new(root).join(".codemark"),
        ));
        let before = files.len();
        let files: Vec<String> =
            files.into_iter().filter(|path| !excludes.is_match(path)).collect();
        tracing::debug!(target: "codemark::finder", %root, %checkout, listed = files.len(), excluded = before - files.len(), "listed a repo's files");
        for path in files {
            let ext = Path::new(&path).extension().and_then(|e| e.to_str()).unwrap_or("");
            let grammar = if !ext.is_empty() && Language::from_extension(ext).is_some() {
                GrammarStatus::Installed
            } else {
                let language = registry.and_then(|index| {
                    index
                        .grammars
                        .iter()
                        .find(|g| {
                            !ext.is_empty()
                                && g.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext))
                        })
                        .map(|g| g.name.clone())
                });
                GrammarStatus::Missing { language }
            };
            rows.push(FinderRow {
                repo_root: root.clone(),
                checkout: checkout.clone(),
                path,
                grammar,
            });
        }
    }
    rows
}

impl BrowserLayout {
    /// Whether bookmark creation mode is on.
    pub fn is_creating_bookmark(&self) -> bool {
        self.finder.is_some()
    }

    /// `f`: start bookmark creation mode with the file filter focused.
    pub(super) fn enter_creation_mode(&mut self) {
        if self.finder.is_some() {
            return;
        }
        tracing::debug!(target: "codemark::finder", "entering bookmark creation mode");
        // A bookmark or step preview still on its way would land on the file
        // preview.
        self.cancel_inflight_preview();
        self.step_preview_dirty = false;
        let saved = SavedBrowse {
            focus: self.focus,
            sizes: PaneSizes {
                left: self.left_pane_size,
                right: self.right_pane_size,
                details: self.details_pane_size,
            },
            right: self.right_pane.active_snapshot(),
        };
        self.finder = Some(FinderState {
            generation: 0,
            rows: Vec::new(),
            indexing: true,
            applied_query: String::new(),
            selected: None,
            pending_preview: None,
            preview_request: 0,
            file: None,
            saved,
            matcher: nucleo_matcher::Matcher::new(nucleo_matcher::Config::DEFAULT.match_paths()),
        });
        self.left_pane.mode = LeftMode::CreateBookmark;
        self.left_pane.file_search.clear();
        self.left_pane_size = LeftPaneSize::Regular;
        self.show_files(Vec::new());
        self.right_pane.set_file_only(true);
        self.show_no_file();
        self.spawn_finder_index();
        self.set_focus(FocusArea::Search);
    }

    /// The preview with no file in it.
    fn show_no_file(&mut self) {
        self.right_pane.show_file(
            self.workspace.focus_db(),
            String::new(),
            String::new(),
            "No file selected: type to find one".to_string(),
        );
    }

    /// The next id for a finder listing or preview read: unique across
    /// visits to the mode, so a result from an earlier visit never matches.
    fn next_finder_id(&mut self) -> u64 {
        self.finder_seq = self.finder_seq.wrapping_add(1);
        self.finder_seq
    }

    /// List the checked repos' tracked files on a background task.
    pub(super) fn spawn_finder_index(&mut self) {
        let generation = self.next_finder_id();
        let Some(finder) = self.finder.as_mut() else { return };
        finder.generation = generation;
        finder.indexing = true;
        let roots: Vec<String> =
            self.workspace.dbs().map(|(root, _)| root.to_string_lossy().to_string()).collect();
        // A file from a repo that is no longer checked can't be bookmarked:
        // its database isn't open. Drop it, and any read of it.
        let gone = |root: &str| !roots.iter().any(|r| r == root);
        // A read already running may be of one: drop whatever is in flight.
        // The listing re-selects and re-reads what is still checked.
        finder.preview_request = 0;
        if finder.pending_preview.as_ref().is_some_and(|(row, _)| gone(&row.repo_root)) {
            finder.pending_preview = None;
        }
        if finder.file.as_ref().is_some_and(|f| gone(&f.row.repo_root)) {
            finder.file = None;
            self.show_no_file();
        }
        let registry = self.registry_client.clone();
        let events = self.event_handler.clone();
        let cwd = self.launch_dir.clone();
        tracing::debug!(target: "codemark::finder", generation, ?roots, ?cwd, "listing tracked files");
        tokio::task::spawn_blocking(move || {
            let index = registry.as_ref().and_then(|client| client.cached_index());
            let rows = index_files(&roots, cwd.as_deref(), index.as_ref());
            let _ = events.send(Event::FinderIndexed { generation, rows });
        });
    }

    /// A listing arrived: keep it if it is the one being waited for.
    pub(super) fn on_finder_indexed(&mut self, generation: u64, rows: &[FinderRow]) {
        let Some(finder) = self.finder.as_mut() else { return };
        if finder.generation != generation {
            tracing::debug!(target: "codemark::finder", generation, "dropping a stale file listing");
            return;
        }
        tracing::debug!(target: "codemark::finder", generation, count = rows.len(), "file listing arrived");
        finder.rows = rows.to_vec();
        finder.indexing = false;
        self.refilter_files(true);
    }

    /// Re-rank the Files list for the filter's query. `force` re-ranks even
    /// when the query hasn't changed (new rows).
    fn refilter_files(&mut self, force: bool) {
        let query = self.left_pane.file_search.query().to_string();
        let multi_repo = self.workspace.is_multi();
        let Some(finder) = self.finder.as_mut() else { return };
        if !force && finder.applied_query == query {
            return;
        }
        finder.applied_query = query.clone();
        let ranked = rank(&finder.rows, &query, multi_repo, &mut finder.matcher);
        let items: Vec<PanelItem> = ranked
            .iter()
            .map(|&i| {
                let row = &finder.rows[i];
                let matched = path_match_indices(row, &query, multi_repo, &mut finder.matcher);
                file_item(row, i, multi_repo).match_indices(matched)
            })
            .collect();
        let keep = finder.selected.clone();
        let rows: Vec<FinderRow> = finder.rows.clone();
        tracing::debug!(target: "codemark::finder", %query, shown = items.len(), total = rows.len(), "ranked files");
        self.show_files(items);
        // A new query puts the best match first; new rows keep the selection.
        if force
            && let Some((root, path)) = keep
            && let Some(index) = rows.iter().position(|r| r.repo_root == root && r.path == path)
            && let Some(list) = self.files_list_mut()
        {
            list.select_by_user_data(&index.to_string());
        }
        self.on_file_selection_moved();
    }

    /// Replace the Files list's rows, selecting the first.
    fn show_files(&mut self, items: Vec<PanelItem>) {
        if let Some(list) = self.files_list_mut() {
            list.set_items(items);
            list.set_selected(0);
        }
    }

    /// The Files list.
    fn files_list_mut(&mut self) -> Option<&mut crate::component::Panel> {
        match self.left_pane.files_panel.panels.first_mut() {
            Some(TabContent::List(panel)) => Some(panel),
            _ => None,
        }
    }

    /// The row the Files list has selected.
    fn selected_file_row(&self) -> Option<FinderRow> {
        let finder = self.finder.as_ref()?;
        let list = match self.left_pane.files_panel.panels.first()? {
            TabContent::List(panel) => panel,
            _ => return None,
        };
        let index: usize = list.selected()?.user_data.as_deref()?.parse().ok()?;
        finder.rows.get(index).cloned()
    }

    /// The selection moved: queue a preview of the new row once it settles.
    fn on_file_selection_moved(&mut self) {
        let row = self.selected_file_row();
        let fire_at = self.tick_count + super::PREVIEW_DEBOUNCE_TICKS;
        let Some(finder) = self.finder.as_mut() else { return };
        finder.selected = row.as_ref().map(|r| (r.repo_root.clone(), r.path.clone()));
        // A read in flight was for an earlier selection: drop its result.
        // (Ids start at 1, so 0 matches none.)
        finder.preview_request = 0;
        let Some(row) = row else {
            finder.pending_preview = None;
            // Nothing is selected: don't leave a file on screen for `m`.
            if finder.file.take().is_some() {
                self.show_no_file();
            }
            return;
        };
        // Already shown, or already queued.
        if finder.file.as_ref().is_some_and(|f| f.row == row) {
            finder.pending_preview = None;
            return;
        }
        finder.pending_preview = Some((row, fire_at));
    }

    /// Tick: read the queued file once the selection has settled. Returns
    /// whether anything changed on screen.
    pub(super) fn maybe_spawn_file_preview(&mut self) -> bool {
        let tick = self.tick_count;
        let ready = self
            .finder
            .as_ref()
            .and_then(|f| f.pending_preview.as_ref())
            .is_some_and(|(_, fire_at)| tick >= *fire_at);
        if !ready {
            return false;
        }
        let request_id = self.next_finder_id();
        let Some(finder) = self.finder.as_mut() else { return false };
        let Some((row, _)) = finder.pending_preview.take() else { return false };
        // A row of a repo unchecked since the listing: its new listing is on
        // the way, and it can't be bookmarked meanwhile.
        if !self.workspace.dbs().any(|(root, _)| root.to_string_lossy() == row.repo_root) {
            tracing::debug!(target: "codemark::finder", path = %row.path, "skipping the preview of an unchecked repo's file");
            return false;
        }
        finder.preview_request = request_id;
        let events = self.event_handler.clone();
        tracing::debug!(target: "codemark::finder", path = %row.path, request_id, "reading a file for the preview");
        tokio::task::spawn_blocking(move || {
            let file = read_file(row);
            let _ = events.send(Event::FilePreviewReady { request_id, file: Box::new(file) });
        });
        false
    }

    /// A file was read: show it if it is still the one being waited for.
    pub(super) fn on_file_preview_ready(&mut self, request_id: u64, file: &FinderFile) {
        let multi_repo = self.workspace.is_multi();
        let Some(finder) = self.finder.as_mut() else { return };
        let selected = finder
            .selected
            .as_ref()
            .is_some_and(|(root, path)| *root == file.row.repo_root && *path == file.row.path);
        if finder.preview_request != request_id || !selected {
            tracing::debug!(target: "codemark::finder", request_id, "dropping a stale file preview");
            return;
        }
        finder.file = Some(file.clone());
        let code = match &file.content {
            FileContent::Text(text) => text.clone(),
            _ => String::new(),
        };
        let header = file_header(file, multi_repo);
        let db = self.workspace.db_for(Some(&file.row.repo_root));
        self.right_pane.show_file(db, code, file.row.extension().to_string(), header);
    }

    /// The grammar `I` should offer to install: the previewed file's, when it
    /// has none.
    pub(super) fn finder_missing_grammar(&self) -> Option<Option<String>> {
        let finder = self.finder.as_ref()?;
        // Only for the file the list selects, once it is the one shown: while
        // a newly selected file loads, the preview still shows the old one.
        let selected = self.selected_file_row();
        let shown = finder.file.as_ref().filter(|file| selected.as_ref() == Some(&file.row));
        if finder.pending_preview.is_some() || shown.is_none() {
            return Some(None);
        }
        Some(shown.and_then(|file| match &file.row.grammar {
            GrammarStatus::Missing { language } => language.clone(),
            GrammarStatus::Installed => None,
        }))
    }

    /// Grammars changed (one was installed): re-list, so the `no grammar`
    /// tags and the preview catch up.
    pub(super) fn finder_grammars_changed(&mut self) {
        if let Some(finder) = self.finder.as_mut() {
            // The preview is re-read once the listing re-selects the file.
            finder.file = None;
        }
        self.spawn_finder_index();
    }

    /// `Esc` past the search bar: back to browse mode as it was.
    pub(super) fn exit_creation_mode(&mut self) {
        let Some(finder) = self.leave_creation_mode() else { return };
        tracing::debug!(target: "codemark::finder", "leaving bookmark creation mode");
        let reading = finder.saved.right.reading();
        self.right_pane.restore_active(finder.saved.right);
        // Reopens what the right pane showed (see `refresh_all_panels`),
        // keeping a browse search's narrowed lists.
        self.refresh_all_panels_preserving_search();
        self.reconcile_preserved_search_rows();
        // The refresh reloaded the overview, Info and Details from the top.
        self.right_pane.restore_reading(reading);
        self.set_focus(finder.saved.focus);
        self.restore_pane_sizes(finder.saved.sizes);
    }

    /// Put back the pane sizes browse mode had (a full-screen preview, say),
    /// after focus moves, which resets the side that loses it. Only the
    /// focused side's: the other keeps its default (see `update_focus_state`).
    fn restore_pane_sizes(&mut self, sizes: PaneSizes) {
        if self.focus == FocusArea::Main {
            self.right_pane_size = sizes.right;
            self.details_pane_size = sizes.details;
        } else {
            self.left_pane_size = sizes.left;
            self.left_pane.set_resize_mode(self.left_pane_size);
        }
    }

    /// Switch the left pane back to browse mode and drop the finder.
    fn leave_creation_mode(&mut self) -> Option<FinderState> {
        let finder = self.finder.take()?;
        self.left_pane.mode = LeftMode::Browse;
        // Before the browse tabs are restored: a hidden tab can't be selected.
        self.right_pane.set_file_only(false);
        self.sync_steps_tab_label();
        self.left_pane.file_search.clear();
        self.left_pane.file_search.set_focus(false);
        self.left_pane.files_panel.set_focus(false);
        if let Some(list) = self.files_list_mut() {
            list.set_items(Vec::new());
        }
        Some(finder)
    }

    /// Keys while creation mode is on. `None` lets the key through to the
    /// normal handling (Tab, pane numbers, the Context panel, the preview's
    /// own motions...).
    pub(super) fn handle_finder_key(&mut self, key: &KeyEvent) -> Option<bool> {
        if !self.should_handle_keybindings() {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match self.focus {
            FocusArea::Search => match key.code {
                KeyCode::Esc => {
                    self.exit_creation_mode();
                    Some(true)
                }
                KeyCode::Enter => Some(self.focus_file_preview()),
                // Tab / Shift+Tab cycle the panels as in browse mode.
                KeyCode::Tab | KeyCode::BackTab => None,
                KeyCode::Down => Some(self.move_file_selection(true)),
                KeyCode::Up => Some(self.move_file_selection(false)),
                KeyCode::Char('n') if ctrl => Some(self.move_file_selection(true)),
                KeyCode::Char('p') if ctrl => Some(self.move_file_selection(false)),
                // Other chords (Ctrl+C quits upstream) aren't typed in.
                KeyCode::Char(_) if ctrl => Some(false),
                _ => {
                    let handled = self.left_pane.file_search.handle_event(&Event::Key(*key));
                    self.refilter_files(false);
                    Some(handled)
                }
            },
            FocusArea::ContentPanel => match key.code {
                KeyCode::Esc => {
                    self.exit_creation_mode();
                    Some(true)
                }
                KeyCode::Enter => Some(self.focus_file_preview()),
                // The list is narrowed by the file filter, not `/`.
                KeyCode::Char('/' | 's') => {
                    self.set_focus(FocusArea::Search);
                    Some(true)
                }
                KeyCode::Tab
                | KeyCode::BackTab
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Char('1'..='5' | 'J' | 'K' | '+' | '=' | '-' | '_') => None,
                _ => {
                    let handled = self.left_pane.files_panel.handle_event(&Event::Key(*key));
                    if self.left_pane.files_panel.take_selection_change().is_some() || handled {
                        self.on_file_selection_moved();
                    }
                    Some(handled)
                }
            },
            FocusArea::Main => match key.code {
                KeyCode::Char('m') if key.modifiers.is_empty() => {
                    self.create_bookmark_here();
                    Some(true)
                }
                // Visual mode, the column cursor and a `/` search go first.
                KeyCode::Esc if !self.preview_wants_esc() && !self.right_pane.search_active() => {
                    self.set_focus(FocusArea::Search);
                    Some(true)
                }
                // Keys that act on a bookmark, a thread or the Content list:
                // there is none of those here.
                KeyCode::Char('c' | 'r' | 'a' | 'E' | 'd' | 'H' | 'o' | 'p' | 'P' | 'S') => {
                    Some(true)
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// The `?` help while creation mode is on.
    pub(super) fn finder_help_bindings(&self) -> Vec<(&'static str, &'static str)> {
        let mut bindings = vec![("q", "Quit"), ("?", "Keybindings"), (",", "Settings")];
        match self.focus {
            FocusArea::Search => bindings.extend([
                ("type", "Find a file"),
                ("↑/↓", "Select file"),
                ("Ctrl+N/P", "Select file"),
                ("Tab", "Next panel (Repos, Files)"),
                ("Enter", "Move into the file"),
                ("Esc", "Leave (back to browsing)"),
            ]),
            FocusArea::ContentPanel => bindings.extend([
                ("j/k", "Select file"),
                ("s or /", "Back to the file filter"),
                ("Enter", "Move into the file"),
                ("Esc", "Leave (back to browsing)"),
            ]),
            FocusArea::Main => bindings.extend([
                ("j/k", "Move the cursor"),
                ("Enter", "Column cursor"),
                ("v", "Select a range"),
                ("m", "Bookmark the selection / enclosing function or type"),
                ("/", "Find in the file"),
                ("Esc", "Back to the file filter"),
            ]),
            _ => bindings.push(("Esc", "Back")),
        }
        if self.missing_grammar_language().is_some() {
            bindings.push(("I", "Install grammar"));
        }
        bindings
    }

    /// The status bar while creation mode is on.
    pub(super) fn finder_context_bindings(&self) -> Vec<crate::ui::KeyBinding> {
        use crate::ui::KeyBinding;
        let mut bindings = Vec::new();
        match self.focus {
            FocusArea::Search | FocusArea::ContentPanel => {
                bindings.push(KeyBinding::new("Enter", "Open file").with_priority(95));
                bindings.push(KeyBinding::new("↑/↓", "Select").with_priority(90));
                bindings.push(KeyBinding::new("Esc", "Leave").with_priority(85));
            }
            FocusArea::Main => {
                bindings.push(KeyBinding::new("m", "Bookmark").with_priority(98));
                bindings.push(KeyBinding::new("v", "Select range").with_priority(90));
                bindings.push(KeyBinding::new("Esc", "Back").with_priority(85));
                bindings.push(KeyBinding::new("/", "Find").with_priority(60));
            }
            _ => bindings.push(KeyBinding::new("Esc", "Back").with_priority(85)),
        }
        if self.missing_grammar_language().is_some() {
            bindings.push(KeyBinding::new("I", "Install grammar").with_priority(97));
        }
        bindings.push(KeyBinding::new("?", "Help").pinned());
        bindings.push(KeyBinding::new(",", "Settings").pinned());
        bindings
    }

    /// Mouse input while creation mode is on: focus follows clicks, the
    /// panes scroll, and a click on a file previews it.
    pub(super) fn handle_finder_mouse(&mut self, event: &Event) -> bool {
        self.handle_mouse_focus(event);
        let left = self.left_pane.handle_event(event);
        let right = self.right_pane.handle_event(event);
        if self.left_pane.files_panel.take_selection_change().is_some() {
            self.on_file_selection_moved();
        }
        left || right
    }

    /// Move the Files list selection from the search bar (`↑`/`↓`).
    fn move_file_selection(&mut self, down: bool) -> bool {
        let Some(list) = self.files_list_mut() else { return false };
        let moved = if down { list.select_next() } else { list.select_previous() };
        // The list tracks its own selection change; drop it, we act now.
        let _ = list.take_selection_change();
        if moved {
            self.on_file_selection_moved();
        }
        true
    }

    /// `Enter`: move into the previewed file. Shows the selected file first
    /// when its read hasn't fired yet.
    fn focus_file_preview(&mut self) -> bool {
        if self.selected_file_row().is_none() {
            return true;
        }
        if let Some(finder) = self.finder.as_mut()
            && let Some((_, fire_at)) = finder.pending_preview.as_mut()
        {
            *fire_at = 0;
        }
        self.maybe_spawn_file_preview();
        self.right_pane.focus_steps();
        self.set_focus(FocusArea::Main);
        true
    }

    /// `m` in the preview: bookmark the visual selection, or the function or
    /// type around the cursor, then open the new bookmark.
    fn create_bookmark_here(&mut self) {
        use codemark_core::engine::comment_anchor::bookmark_range_for_comment;
        use codemark_core::engine::new_bookmark::{NewBookmark, create_from_source};

        let Some(file) = self.finder.as_ref().and_then(|f| f.file.clone()) else {
            self.notify(false, "Pick a file first".into());
            return;
        };
        // The preview must show the selected file, read to the end: not the
        // previous one while the selection's read is queued or running.
        let settled = self.finder.as_ref().is_some_and(|f| f.pending_preview.is_none())
            && self.selected_file_row().as_ref() == Some(&file.row);
        if !settled {
            self.notify(false, "The file is still loading".into());
            return;
        }
        // Its repo must still be checked, or `db_for` would pick another
        // repo's database.
        let checked = self
            .workspace
            .dbs()
            .any(|(root, _)| root.to_string_lossy() == file.row.repo_root.as_str());
        if !checked {
            self.notify(false, "This file's repo is no longer checked".into());
            return;
        }
        if let Some(why) = blocker(&file) {
            // A missing or unreadable file may be fixed by now: read it again
            // (in the background), so the next `m` sees it. A text file only
            // missing its grammar reloads when the grammar is installed.
            if !matches!(file.content, FileContent::Text(_))
                && let Some(finder) = self.finder.as_mut()
            {
                tracing::debug!(target: "codemark::finder", path = %file.row.path, "re-reading a blocked file");
                finder.pending_preview = Some((file.row.clone(), self.tick_count));
            }
            self.notify(false, why);
            return;
        }
        // The bookmark is cut from the preview: if an editor changed the file
        // since, it would name code that is no longer there. Show the file as
        // it is now and let the user pick again. (A `stat`, not a re-read: the
        // read stays off the UI thread.)
        let path = Path::new(&file.row.checkout).join(&file.row.path);
        let now = std::fs::metadata(&path).ok().map(|meta| FileStamp::of(&meta));
        if now.is_none() || now != file.stamp {
            tracing::debug!(target: "codemark::finder", path = %file.row.path, "file changed since the preview; reloading");
            if let Some(finder) = self.finder.as_mut() {
                finder.pending_preview = Some((file.row.clone(), self.tick_count));
            }
            self.notify(
                false,
                "The file changed on disk: check the reloaded preview, then press `m` again".into(),
            );
            return;
        }
        let ext = file.row.extension().to_string();
        let Some(language) = Language::from_extension(&ext) else {
            self.notify(false, format!("No grammar for `.{ext}`"));
            return;
        };
        let Some(preview) = self.right_pane.steps.get_step_preview_mut() else { return };
        let code = preview.code().to_string();
        let Some((line, col)) = preview.cursor_position() else {
            self.notify(false, "Move the cursor into the code to bookmark".into());
            return;
        };
        let visual = preview.visual_selection();

        // A selection is bookmarked as is (the query widens it to the node it
        // can name); the cursor alone takes its function or type.
        let range = match visual {
            Some((start, end)) => super::comment_draft::selection_span(&code, start, end)
                .ok_or_else(|| "The selection is outside the code".to_string()),
            None => {
                let at = match col.and_then(|c| super::comment_draft::point_offset(&code, line, c))
                {
                    Some(offset) => Some((offset, offset)),
                    None => super::inline_threads::trimmed_line_span(&code, line, line),
                };
                match at {
                    Some(at) => bookmark_range_for_comment(&code, &language, at)
                        .map_err(|e| e.to_string()),
                    None => Err("The cursor line is blank: move into a function or type, or select a range with `v`".to_string()),
                }
            }
        };
        let range = match range {
            Ok(range) => range,
            Err(why) => {
                tracing::debug!(target: "codemark::finder", %why, "nothing to bookmark at the cursor");
                self.notify(false, format!("Nothing to bookmark here: {why}"));
                return;
            }
        };

        let repo_root = file.row.repo_root.clone();
        // Git is asked about the checkout the file was read from: its HEAD,
        // and its copy of the file (a bare clone's root has neither).
        let root = std::path::PathBuf::from(&file.row.checkout);
        let db = self.workspace.db_for(Some(&repo_root));
        let context = codemark_core::git::context::detect_context(&root);
        let commit_hash = context.as_ref().and_then(|ctx| ctx.head_commit.clone());
        // Judge the code the user saw, not the file now on disk. The path is
        // project-relative; git's tree names it from the repository root,
        // which is above the project when it is nested (`pkg/.codemark/`).
        let git_path = codemark_core::git::files::project_prefix(&root)
            .map(|prefix| format!("{prefix}{}", file.row.path))
            .unwrap_or_else(|_| file.row.path.clone());
        let is_dirty = commit_hash.as_deref().is_none_or(|commit| {
            codemark_core::git::context::read_file_at_commit(&root, commit, &git_path)
                .map_or(true, |committed| committed != code)
        });
        // Read from a linked worktree (of an ordinary or a bare clone), the
        // bookmark records its branch so it keeps opening there, as the CLI's
        // `add` does; the main checkout records none. The repository is named
        // by its own root, not `repo_root`, which is below it for a nested
        // project (`pkg/.codemark/`).
        let branch = context.as_ref().and_then(|ctx| {
            codemark_core::git::context::checkout_for_file(
                &ctx.repo_root,
                &root.join(&file.row.path),
            )
            .worktree_branch
        });
        let repo_id = db.get_repo_by_root(&repo_root).ok().flatten().map(|r| r.id).or_else(|| {
            db.list_repos().ok().filter(|repos| repos.len() == 1).map(|mut r| r.remove(0).id)
        });
        let author = super::comment_draft::comment_author();
        let created = create_from_source(
            db,
            &NewBookmark {
                source: &code,
                language: &language,
                file_path: &file.row.path,
                byte_range: range,
                created_by: &author,
                repo_id,
                commit_hash,
                is_dirty,
                branch,
                collection: None,
            },
        );
        let created = match created {
            Ok(created) => created,
            Err(codemark_core::error::Error::AmbiguousQuery { .. }) => {
                self.notify(
                    false,
                    "Can't tell this code apart from a look-alike: select a narrower range with `v`"
                        .into(),
                );
                return;
            }
            Err(e) => {
                tracing::warn!(target: "codemark::finder", error = %e, path = %file.row.path, "creating a bookmark failed");
                self.notify(false, format!("Could not bookmark the code: {e}"));
                return;
            }
        };
        tracing::info!(
            target: "codemark::finder",
            id = %created.id,
            is_new = created.is_new,
            path = %file.row.path,
            lines = ?created.lines,
            "bookmark created from the file finder"
        );
        // The write is ours: don't let the external-write poll rebuild again.
        self.absorb_own_writes();
        let message = format!(
            "{} {}:{}-{}",
            if created.is_new { "Bookmarked" } else { "Already bookmarked:" },
            file.row.path,
            created.lines.0 + 1,
            created.lines.1 + 1
        );
        self.open_created_bookmark(&created.id, &repo_root);
        self.notify(true, message);
    }

    /// Leave creation mode onto bookmark `id`: the Bookmarks tab, with any
    /// search or filter that would hide it cleared, and the preview focused
    /// on its code so `c` comments right away.
    fn open_created_bookmark(&mut self, id: &str, repo_root: &str) {
        let Some(finder) = self.leave_creation_mode() else { return };

        // Nothing may hide the new row: the search, the tag filters and the
        // list's `/` filter (a tab change clears the stored one).
        self.left_pane.search.clear();
        self.clear_search_requests();
        for panel in &mut self.left_pane.filters_panel.panels {
            if let TabContent::List(list) = panel {
                list.deactivate_all();
            }
        }
        let bookmarks = self.tab_position(ContentTab::Bookmarks);
        self.left_pane.content_panel.tabs.set_selected(bookmarks);
        self.left_pane.content_panel.tab_changed.set(true);
        if let Some(list) = self.left_pane.content_panel.get_list_panel_mut(bookmarks) {
            list.set_filter("");
        }
        self.refresh_tags();
        self.sync_steps_tab_label();

        // The refresh reopens the right pane from these.
        let db = self.workspace.db_for(Some(repo_root));
        self.right_pane.restore_active(ActiveSnapshot::default());
        self.right_pane.active_bookmark_id = Some(id.to_string());
        self.right_pane.active_repo_root = super::RightPane::repo_root_of(db);
        self.refresh_all_panels();
        if let Some(list) = self.left_pane.content_panel.get_list_panel_mut(bookmarks) {
            let root = repo_root.to_string();
            if !list.select_by_identity(id, Some(&root)) {
                list.select_by_user_data(id);
            }
            let _ = list.take_selection_change();
        }
        self.previewed_selection = Some((ContentTab::Bookmarks, id.to_string()));
        self.right_pane.focus_steps();
        self.set_focus(FocusArea::Main);
        // The preview's size, but not an expanded Details: it would cover the
        // new bookmark's code, which has the focus.
        let details = super::DetailsPaneSize::Regular;
        self.restore_pane_sizes(PaneSizes { details, ..finder.saved.sizes });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(root: &str, path: &str) -> FinderRow {
        FinderRow {
            repo_root: root.into(),
            checkout: root.into(),
            path: path.into(),
            grammar: GrammarStatus::Installed,
        }
    }

    fn matcher() -> nucleo_matcher::Matcher {
        nucleo_matcher::Matcher::new(nucleo_matcher::Config::DEFAULT.match_paths())
    }

    fn ranked_paths(rows: &[FinderRow], query: &str, multi: bool) -> Vec<String> {
        rank(rows, query, multi, &mut matcher()).into_iter().map(|i| rows[i].path.clone()).collect()
    }

    #[test]
    fn an_empty_query_lists_every_file_in_order() {
        let rows = vec![row("/r", "a.rs"), row("/r", "b/c.rs"), row("/r", "d.rs")];
        assert_eq!(ranked_paths(&rows, "", false), vec!["a.rs", "b/c.rs", "d.rs"]);
        assert_eq!(ranked_paths(&rows, "   ", false).len(), 3);
    }

    #[test]
    fn a_query_keeps_fuzzy_matches_best_first() {
        let rows = vec![
            row("/r", "crates/core/src/query/generator.rs"),
            row("/r", "crates/tui/src/browser/left_pane.rs"),
            row("/r", "README.md"),
        ];
        let ranked = ranked_paths(&rows, "lftpane", false);
        assert_eq!(ranked, vec!["crates/tui/src/browser/left_pane.rs"]);
        assert_eq!(
            ranked_paths(&rows, "generator", false)[0],
            "crates/core/src/query/generator.rs"
        );
        assert!(ranked_paths(&rows, "zzzz", false).is_empty());
    }

    #[test]
    fn equal_scores_prefer_the_shorter_path() {
        let rows = vec![row("/r", "deep/nested/lib.rs"), row("/r", "lib.rs")];
        assert_eq!(ranked_paths(&rows, "lib.rs", false), vec!["lib.rs", "deep/nested/lib.rs"]);
    }

    #[test]
    fn multi_repo_matches_the_repo_name() {
        let rows = vec![row("/x/alpha", "src/main.rs"), row("/x/beta", "src/main.rs")];
        let ranked = rank(&rows, "beta main", true, &mut matcher());
        assert_eq!(ranked, vec![1]);
        // Single-repo mode doesn't see repo names.
        assert!(rank(&rows, "beta main", false, &mut matcher()).is_empty());
    }

    #[test]
    fn match_indices_point_into_the_path() {
        let r = row("/x/beta", "src/main.rs");
        let mut m = matcher();
        assert_eq!(path_match_indices(&r, "main", false, &mut m), vec![4, 5, 6, 7]);
        // The repo-name prefix is matched but its indices are dropped.
        assert_eq!(path_match_indices(&r, "beta main", true, &mut m), vec![4, 5, 6, 7]);
        assert!(path_match_indices(&r, "  ", false, &mut m).is_empty());
        // Decomposed Unicode (`e` + combining acute) still yields char
        // indices: "main" is chars 5..=8 of "é/e\u{301}/main.rs".
        let decomposed = row("/x/beta", "é/e\u{301}/main.rs");
        assert_eq!(path_match_indices(&decomposed, "main", false, &mut m), vec![5, 6, 7, 8]);
        assert_eq!(path_match_indices(&decomposed, "beta main", true, &mut m), vec![5, 6, 7, 8]);
    }

    #[test]
    fn ranking_is_capped() {
        let rows: Vec<FinderRow> =
            (0..MAX_ROWS_SHOWN + 10).map(|i| row("/r", &format!("f{i}.rs"))).collect();
        assert_eq!(rank(&rows, "", false, &mut matcher()).len(), MAX_ROWS_SHOWN);
        assert_eq!(rank(&rows, "f", false, &mut matcher()).len(), MAX_ROWS_SHOWN);
    }

    #[test]
    fn rows_tag_missing_grammars_and_repos() {
        let mut swift = row("/x/app", "Sources/App.swift");
        swift.grammar = GrammarStatus::Missing { language: Some("swift".into()) };
        let item = file_item(&swift, 3, true);
        assert_eq!(item.get_secondary_text(), Some("no swift grammar"));
        assert_eq!(item.get_metadata(), Some("app"));
        assert_eq!(item.user_data.as_deref(), Some("3"));
        assert_eq!(item.repo_root(), Some("/x/app"));

        let plain = file_item(&row("/x/app", "a.rs"), 0, false);
        assert_eq!(plain.get_secondary_text(), None);
        assert_eq!(plain.get_metadata(), None);
    }

    #[test]
    fn blockers_explain_what_cant_be_bookmarked() {
        let file = |row: FinderRow, content| FinderFile { row, content, stamp: None };
        let text = || FileContent::Text("fn f() {}".into());
        assert_eq!(blocker(&file(row("/r", "a.rs"), text())), None);
        assert!(
            blocker(&file(row("/r", "a.rs"), FileContent::NotFound))
                .unwrap()
                .contains("no longer on disk")
        );
        assert!(
            blocker(&file(row("/r", "a.png"), FileContent::Binary)).unwrap().contains("Binary")
        );

        let mut swift = row("/r", "a.swift");
        swift.grammar = GrammarStatus::Missing { language: Some("swift".into()) };
        assert!(blocker(&file(swift, text())).unwrap().contains("press `I`"));
        let mut unknown = row("/r", "a.zzz");
        unknown.grammar = GrammarStatus::Missing { language: None };
        let why = blocker(&file(unknown, text())).unwrap();
        assert!(why.contains("`.zzz`") && why.contains("codemark languages add"));
    }

    #[test]
    fn reading_tells_text_binary_and_missing_apart() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        std::fs::write(dir.path().join("a.rs"), "fn f() {}").unwrap();
        std::fs::write(dir.path().join("b.bin"), [0x89, 0x50, 0x00, 0x01]).unwrap();
        std::fs::write(dir.path().join("c.txt"), [0xff, 0xfe, 0x41]).unwrap();

        assert_eq!(read_file(row(&root, "a.rs")).content, FileContent::Text("fn f() {}".into()));
        assert_eq!(read_file(row(&root, "b.bin")).content, FileContent::Binary);
        assert_eq!(read_file(row(&root, "c.txt")).content, FileContent::Binary);
        assert_eq!(read_file(row(&root, "gone.rs")).content, FileContent::NotFound);
    }

    #[test]
    fn indexing_tags_grammars_from_the_registry() {
        use codemark_core::grammar::registry_source::RegistryIndex;
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        std::fs::write(dir.path().join("main.dart"), "void main() {}").unwrap();
        std::fs::write(dir.path().join("App.zzlang"), "x").unwrap();
        std::fs::write(dir.path().join("notes.qqq"), "x").unwrap();
        let mut index = repo.index().unwrap();
        index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None).unwrap();
        index.write().unwrap();

        let registry: RegistryIndex = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "grammars": [{ "name": "zzlang", "extensions": ["zzlang"], "profile_url": "p" }]
        }))
        .unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let rows = index_files(std::slice::from_ref(&root), None, Some(&registry));
        let status = |path: &str| rows.iter().find(|r| r.path == path).unwrap().grammar.clone();
        // Dart is built in.
        assert_eq!(status("main.dart"), GrammarStatus::Installed);
        assert_eq!(
            status("App.zzlang"),
            GrammarStatus::Missing { language: Some("zzlang".into()) }
        );
        assert_eq!(status("notes.qqq"), GrammarStatus::Missing { language: None });

        // A path that isn't a repo is skipped, not an error.
        let not_a_repo = tempfile::tempdir().unwrap();
        assert!(
            index_files(&[not_a_repo.path().to_string_lossy().to_string()], None, None).is_empty()
        );
    }

    #[test]
    fn a_bare_clone_lists_and_reads_the_current_worktree() {
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("lib.rs"), "fn a() {}\n").unwrap();
        git(&src, &["init", "-q"]);
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "init"]);
        // `mono/.bare` plus a `.git` file, worktrees beside it.
        let mono = tmp.path().join("mono");
        std::fs::create_dir_all(&mono).unwrap();
        git(&mono, &["clone", "-q", "--bare", src.to_str().unwrap(), ".bare"]);
        std::fs::write(mono.join(".git"), "gitdir: ./.bare\n").unwrap();
        git(&mono, &["worktree", "add", "-q", "main"]);
        let worktree = mono.join("main");

        // The database's root, where `.codemark/` goes, has no files.
        let root = codemark_core::git::context::detect_context(&worktree).unwrap().repo_root;
        let root = root.to_string_lossy().to_string();
        let rows = index_files(std::slice::from_ref(&root), Some(&worktree), None);
        assert_eq!(rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(), vec!["lib.rs"]);
        let row = rows[0].clone();
        assert_eq!(row.repo_root, root);
        assert_eq!(
            std::fs::canonicalize(&row.checkout).unwrap(),
            std::fs::canonicalize(&worktree).unwrap()
        );
        assert_eq!(read_file(row).content, FileContent::Text("fn a() {}\n".into()));
    }

    // ── Bookmark creation mode, end to end ─────────────────────────────────

    use super::super::{DetailsPaneSize, RightPaneFocus, RightPaneSize};
    use crate::event::{EventHandler, EventHandlerConfig};
    use codemark_core::storage::db::Database;

    const DART: &str = "int add(int a, int b) {\n  return a + b;\n}\n\nclass Greeter {\n  String greet(String name) {\n    return 'Hello $name';\n  }\n}\n";

    /// A git repo with a `.codemark` database and committed files: a Dart
    /// file (the built-in grammar), one no grammar parses, a binary in no
    /// excluded format, and an image and a lockfile the finder leaves out.
    fn git_repo() -> std::path::PathBuf {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        std::mem::forget(dir);
        Database::create(&root.join(".codemark").join("codemark.db")).expect("init db");
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(root.join("lib/main.dart"), DART).unwrap();
        std::fs::write(root.join("notes.zzz"), "plain words\n").unwrap();
        std::fs::write(root.join("logo.dat"), [0u8, 1, 2]).unwrap();
        std::fs::write(root.join("lib/icon.PNG"), [0x89u8, 0x50]).unwrap();
        std::fs::write(root.join("Cargo.lock"), "# lock\n").unwrap();
        let repo = git2::Repository::init(&root).unwrap();
        let mut index = repo.index().unwrap();
        for path in ["lib/main.dart", "notes.zzz", "logo.dat", "lib/icon.PNG", "Cargo.lock"] {
            index.add_path(Path::new(path)).unwrap();
        }
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("t", "t@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[]).unwrap();
        root
    }

    fn layout_on(root: &Path) -> BrowserLayout {
        let db = Database::open(&root.join(".codemark").join("codemark.db")).expect("open db");
        let handler = EventHandler::new(EventHandlerConfig::default()).expect("event handler");
        BrowserLayout::new(db, handler)
    }

    fn key(layout: &mut BrowserLayout, code: KeyCode) {
        layout.handle_event(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn type_str(layout: &mut BrowserLayout, text: &str) {
        for c in text.chars() {
            key(layout, KeyCode::Char(c));
        }
    }

    /// Handle background events until `done` holds (10s at most).
    async fn pump_until(layout: &mut BrowserLayout, done: impl Fn(&BrowserLayout) -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !done(layout) {
                let event = layout.event_handler.next().await.expect("event");
                layout.handle_event(&event);
            }
        })
        .await
        .expect("background work finished");
    }

    async fn wait_indexed(layout: &mut BrowserLayout) {
        pump_until(layout, |l| l.finder.as_ref().is_some_and(|f| !f.indexing)).await;
    }

    /// Ticks until the queued preview fires, then the read it started.
    async fn wait_previewed(layout: &mut BrowserLayout, path: &str) {
        wait_shown(layout, |file| file.row.path == path).await;
    }

    /// Tick and pump until the preview shows a file `done` accepts.
    async fn wait_shown(layout: &mut BrowserLayout, done: impl Fn(&FinderFile) -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let shown = layout.finder.as_ref().and_then(|f| f.file.as_ref()).is_some_and(&done);
                if shown {
                    break;
                }
                layout.handle_event(&Event::Tick);
                if let Ok(Ok(event)) = tokio::time::timeout(
                    std::time::Duration::from_millis(50),
                    layout.event_handler.next(),
                )
                .await
                {
                    layout.handle_event(&event);
                }
            }
        })
        .await
        .expect("file previewed");
    }

    fn listed_files(layout: &BrowserLayout) -> Vec<String> {
        match layout.left_pane.files_panel.panels.first() {
            Some(TabContent::List(list)) => {
                list.all_items().iter().map(|i| i.text().to_string()).collect()
            }
            _ => Vec::new(),
        }
    }

    fn render(layout: &BrowserLayout) -> String {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|f| Component::render(layout, f.area(), f.buffer_mut())).unwrap();
        let buffer = terminal.backend().buffer();
        (0..40)
            .map(|y| (0..140).map(|x| buffer[(x, y)].symbol()).collect::<String>() + "\n")
            .collect()
    }

    /// Open the finder on `query`'s best match and move into its preview.
    async fn open_file(layout: &mut BrowserLayout, query: &str, path: &str) {
        key(layout, KeyCode::Char('f'));
        wait_indexed(layout).await;
        type_str(layout, query);
        key(layout, KeyCode::Enter);
        wait_previewed(layout, path).await;
        assert_eq!(layout.focus, FocusArea::Main);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f_swaps_the_left_pane_and_esc_restores_it() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        layout.set_focus(FocusArea::ContentPanel);
        let before = render(&layout);
        assert!(before.contains("Tags"), "browse mode shows the filters:\n{before}");

        key(&mut layout, KeyCode::Char('f'));
        assert!(layout.is_creating_bookmark());
        assert_eq!(layout.focus, FocusArea::Search);
        wait_indexed(&mut layout).await;
        assert_eq!(listed_files(&layout), vec!["lib/main.dart", "logo.dat", "notes.zzz"]);
        let screen = render(&layout);
        assert!(screen.contains("Files"), "the Files list is shown:\n{screen}");
        assert!(!screen.contains("Tags"), "the filters are hidden:\n{screen}");
        assert!(!screen.contains("FTS"), "the file filter has no modes:\n{screen}");
        assert!(screen.contains("no grammar"), "notes.zzz is tagged:\n{screen}");

        // Typing narrows the list live; `2` is typed, not a pane jump.
        type_str(&mut layout, "dart");
        assert_eq!(listed_files(&layout), vec!["lib/main.dart"]);
        assert_eq!(layout.left_pane.file_search.query(), "dart");
        assert!(layout.left_pane.search.query().is_empty(), "browse search untouched");

        // A listing for another generation is dropped.
        layout.on_finder_indexed(0, &[]);
        assert_eq!(listed_files(&layout), vec!["lib/main.dart"]);

        // Esc from the bar leaves the mode, back where browse mode was.
        key(&mut layout, KeyCode::Esc);
        assert!(!layout.is_creating_bookmark());
        assert_eq!(layout.focus, FocusArea::ContentPanel);
        let after = render(&layout);
        assert!(after.contains("Tags"), "browse mode is back:\n{after}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_mode_previews_the_code_alone() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        layout.set_focus(FocusArea::Main);
        layout.right_pane.focus_details();
        let before = render(&layout);
        assert!(before.contains("Info") && before.contains("Details"), "{before}");

        // One "File" tab, no Info/Query, no Details: what blocks the file is
        // in the header instead.
        key(&mut layout, KeyCode::Char('f'));
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps);
        wait_indexed(&mut layout).await;
        type_str(&mut layout, "notes");
        key(&mut layout, KeyCode::Enter);
        wait_previewed(&mut layout, "notes.zzz").await;
        let screen = render(&layout);
        assert!(screen.contains("File"), "{screen}");
        for hidden in ["Steps", "Content", "Info", "Query", "Details"] {
            assert!(!screen.contains(hidden), "{hidden} is hidden:\n{screen}");
        }
        assert!(screen.contains("notes.zzz · "), "the blocker is in the header:\n{screen}");
        layout.right_pane.cycle_internal_focus(true);
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Steps, "Details can't take focus");

        // Back to browse: the usual tabs, and the Details focus.
        key(&mut layout, KeyCode::Esc);
        key(&mut layout, KeyCode::Esc);
        assert!(!layout.is_creating_bookmark());
        let after = render(&layout);
        assert!(after.contains("Info") && after.contains("Details"), "{after}");
        assert_eq!(layout.right_pane.focused, RightPaneFocus::Details);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn creating_from_an_expanded_details_shows_the_new_code() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        layout.set_focus(FocusArea::Main);
        layout.details_pane_size = DetailsPaneSize::Half;
        open_file(&mut layout, "main", "lib/main.dart").await;
        for _ in 0..6 {
            key(&mut layout, KeyCode::Char('j'));
        }
        key(&mut layout, KeyCode::Char('m'));
        assert!(!layout.is_creating_bookmark());
        assert_eq!(layout.details_pane_size, DetailsPaneSize::Regular, "the code isn't covered");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn m_retries_a_file_that_was_missing() {
        let root = git_repo();
        std::fs::remove_file(root.join("lib/main.dart")).unwrap();
        let mut layout = layout_on(&root);
        open_file(&mut layout, "main", "lib/main.dart").await;
        assert_eq!(
            layout.finder.as_ref().unwrap().file.as_ref().unwrap().content,
            FileContent::NotFound
        );

        // Put back, then `m`: blocked this time, but the file is read again.
        std::fs::write(root.join("lib/main.dart"), DART).unwrap();
        key(&mut layout, KeyCode::Char('m'));
        assert!(layout.is_creating_bookmark());
        wait_shown(&mut layout, |file| matches!(file.content, FileContent::Text(_))).await;
        for _ in 0..6 {
            key(&mut layout, KeyCode::Char('j'));
        }
        key(&mut layout, KeyCode::Char('m'));
        assert!(!layout.is_creating_bookmark(), "bookmarked once it is back");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leaving_restores_a_full_screen_preview() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        layout.set_focus(FocusArea::Main);
        layout.right_pane_size = RightPaneSize::PreviewOnly;
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        assert_eq!(
            layout.right_pane_size,
            RightPaneSize::Regular,
            "the finder needs the left pane"
        );
        key(&mut layout, KeyCode::Esc);
        assert_eq!(layout.focus, FocusArea::Main);
        assert_eq!(layout.right_pane_size, RightPaneSize::PreviewOnly);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tab_cycles_the_bar_the_repos_and_the_files() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        assert_eq!(layout.focus, FocusArea::Search);
        key(&mut layout, KeyCode::Tab);
        assert_eq!(layout.focus, FocusArea::ContextPanel, "Repos come after the bar");
        key(&mut layout, KeyCode::Tab);
        assert_eq!(layout.focus, FocusArea::ContentPanel, "then the Files list");
        key(&mut layout, KeyCode::Tab);
        assert_eq!(layout.focus, FocusArea::Search, "and back around, skipping Filters");
        key(&mut layout, KeyCode::BackTab);
        assert_eq!(layout.focus, FocusArea::ContentPanel);
        assert!(layout.is_creating_bookmark(), "Tab never types into the filter");
        assert!(layout.left_pane.file_search.query().is_empty());
    }

    #[test]
    fn default_exclusions_cover_binary_formats_and_lockfiles() {
        let set = exclusions(&[]);
        for path in [
            "logo.png",
            "assets/img/Photo.JPG",
            "fonts/Inter.woff2",
            "dist/app.tar.gz",
            "docs/spec.pdf",
            "target/lib.so",
            "Cargo.lock",
            "web/package-lock.json",
            ".codemark/codemark.db",
            "sub/.DS_Store",
        ] {
            assert!(set.is_match(path), "{path} is excluded");
        }
        for path in ["src/main.rs", "README.md", "icon.svg", "locks/Cargo.lock.rs", "docs/png.md"] {
            assert!(!set.is_match(path), "{path} is listed");
        }
    }

    #[test]
    fn config_patterns_add_to_the_defaults() {
        let set =
            exclusions(&["*.snap".into(), "fixtures/**".into(), "/gen/*.rs".into(), "[".into()]);
        assert!(set.is_match("crates/tui/src/snapshots/a.snap"), "no slash: any depth");
        assert!(set.is_match("fixtures/deep/x.rs"), "a slash: from the root");
        assert!(!set.is_match("tests/fixtures/x.rs"), "anchored to the root");
        assert!(set.is_match("gen/out.rs"));
        assert!(!set.is_match("src/gen/out.rs"));
        assert!(set.is_match("a.png"), "the defaults still apply; the bad `[` is skipped");
    }

    #[test]
    fn indexing_applies_the_project_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join(".codemark")).unwrap();
        std::fs::write(
            dir.path().join(".codemark/config.toml"),
            "[tui]\nfinder_exclude = [\"*.gen.dart\"]\n",
        )
        .unwrap();
        for (path, body) in
            [("a.dart", "void a() {}"), ("b.gen.dart", "void b() {}"), ("c.png", "x")]
        {
            std::fs::write(dir.path().join(path), body).unwrap();
        }
        let mut index = repo.index().unwrap();
        index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None).unwrap();
        index.write().unwrap();
        let rows = index_files(&[dir.path().to_string_lossy().to_string()], None, None);
        let paths: Vec<&str> = rows.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["a.dart"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrows_in_the_bar_move_the_selection_and_esc_steps_back() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        key(&mut layout, KeyCode::Down);
        assert_eq!(layout.selected_file_row().unwrap().path, "logo.dat");
        assert_eq!(layout.focus, FocusArea::Search, "the bar keeps focus");
        wait_previewed(&mut layout, "logo.dat").await;

        key(&mut layout, KeyCode::Up);
        assert_eq!(layout.selected_file_row().unwrap().path, "lib/main.dart");
        key(&mut layout, KeyCode::Enter);
        assert_eq!(layout.focus, FocusArea::Main);
        // Esc in the preview goes back to the bar, then out of the mode.
        key(&mut layout, KeyCode::Esc);
        assert_eq!(layout.focus, FocusArea::Search);
        assert!(layout.is_creating_bookmark());
        key(&mut layout, KeyCode::Esc);
        assert!(!layout.is_creating_bookmark());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn m_bookmarks_the_function_at_the_cursor_and_opens_it() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        open_file(&mut layout, "main", "lib/main.dart").await;

        // Line 7 (`return 'Hello $name';`): the landmark around it is the
        // `Greeter` class. (A top-level Dart function's body is a sibling of
        // its signature, not inside it, so no landmark encloses `add`'s body.)
        for _ in 0..6 {
            key(&mut layout, KeyCode::Char('j'));
        }
        key(&mut layout, KeyCode::Char('m'));

        assert!(!layout.is_creating_bookmark(), "creating leaves the mode");
        let db = layout.workspace.db_for(Some(&root.to_string_lossy()));
        let bookmarks = db.list_bookmarks(&Default::default()).unwrap();
        assert_eq!(bookmarks.len(), 1, "one bookmark created");
        let bookmark = &bookmarks[0];
        assert_eq!(bookmark.file_path, "lib/main.dart");
        assert!(bookmark.query.contains("Greeter"), "the enclosing type: {}", bookmark.query);
        assert!(db.list_collections().unwrap().is_empty(), "standalone");

        // On the new bookmark, in the Bookmarks tab, with the preview focused.
        assert_eq!(layout.focus, FocusArea::Main);
        assert_eq!(layout.right_pane.active_bookmark_id.as_deref(), Some(bookmark.id.as_str()));
        assert_eq!(layout.active_content_tab(), Some(ContentTab::Bookmarks));
        let selected = layout
            .left_pane
            .content_panel
            .active_panel()
            .and_then(|p| p.selected())
            .and_then(|i| i.user_data.clone());
        assert_eq!(selected.as_deref(), Some(bookmark.id.as_str()));
        let toast = layout.take_pending_notification().expect("toast");
        assert!(
            toast.success && toast.message.starts_with("Bookmarked lib/main.dart:5-9"),
            "{}",
            toast.message
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_bookmark_from_a_linked_worktree_reopens_there() {
        let root = git_repo();
        let worktree = root.join(".worktrees/feature");
        let out = std::process::Command::new("git")
            .args(["worktree", "add", "-q", "-b", "feature"])
            .arg(&worktree)
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        // Only on the worktree's branch: the main checkout has no such file.
        std::fs::write(worktree.join("lib/extra.dart"), DART).unwrap();
        let out = std::process::Command::new("git")
            .args(["add", "lib/extra.dart"])
            .current_dir(&worktree)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

        let mut layout = layout_on(&root);
        layout.launch_dir = Some(worktree.clone());
        open_file(&mut layout, "extra", "lib/extra.dart").await;
        for _ in 0..6 {
            key(&mut layout, KeyCode::Char('j'));
        }
        key(&mut layout, KeyCode::Char('m'));

        let db = layout.workspace.db_for(Some(&root.to_string_lossy()));
        let bookmarks = db.list_bookmarks(&Default::default()).unwrap();
        assert_eq!(bookmarks.len(), 1, "one bookmark created");
        let bookmark = &bookmarks[0];
        assert_eq!(bookmark.file_path, "lib/extra.dart", "repo-relative, not under .worktrees/");
        assert_eq!(bookmark.branch.as_deref(), Some("feature"));
        let opens_in = codemark_core::git::checkout::Worktrees::for_db(db.path())
            .checkout_for_bookmark(db, bookmark);
        assert_eq!(
            opens_in.worktree_root().map(|p| std::fs::canonicalize(p).unwrap()),
            Some(std::fs::canonicalize(&worktree).unwrap())
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn m_with_a_visual_selection_bookmarks_the_selected_code() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        open_file(&mut layout, "main", "lib/main.dart").await;

        // `String greet(...)` through `return ...;`, inside `Greeter`.
        for _ in 0..5 {
            key(&mut layout, KeyCode::Char('j'));
        }
        key(&mut layout, KeyCode::Char('v'));
        key(&mut layout, KeyCode::Char('j'));
        key(&mut layout, KeyCode::Char('m'));

        let db = layout.workspace.db_for(Some(&root.to_string_lossy()));
        let bookmarks = db.list_bookmarks(&Default::default()).unwrap();
        assert_eq!(bookmarks.len(), 1);
        assert!(bookmarks[0].query.contains("greet"), "{}", bookmarks[0].query);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn m_is_blocked_without_a_grammar_and_on_binaries() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        open_file(&mut layout, "zzz", "notes.zzz").await;
        key(&mut layout, KeyCode::Char('m'));
        assert!(layout.is_creating_bookmark(), "still in the mode");
        let toast = layout.take_pending_notification().expect("toast");
        assert!(
            !toast.success && toast.message.contains("No grammar for `.zzz`"),
            "{}",
            toast.message
        );

        key(&mut layout, KeyCode::Esc);
        layout.left_pane.file_search.clear();
        type_str(&mut layout, "logo");
        key(&mut layout, KeyCode::Enter);
        wait_previewed(&mut layout, "logo.dat").await;
        key(&mut layout, KeyCode::Char('m'));
        let toast = layout.take_pending_notification().expect("toast");
        assert!(toast.message.contains("Binary"), "{}", toast.message);

        let db = layout.workspace.db_for(Some(&root.to_string_lossy()));
        assert!(db.list_bookmarks(&Default::default()).unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_bookmark_lands_in_the_repo_the_file_is_from() {
        let root_a = git_repo();
        let root_b = git_repo();
        let mut layout = layout_on(&root_a);
        layout.workspace.set_scope(&[root_a.clone(), root_b.clone()]).unwrap();
        layout.after_scope_change();

        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        assert_eq!(listed_files(&layout).len(), 6, "both repos' files");
        let name_b = root_b.file_name().unwrap().to_string_lossy().to_string();
        type_str(&mut layout, &format!("{name_b} main"));
        let picked = layout.selected_file_row().expect("a match");
        assert_eq!(picked.repo_root, root_b.to_string_lossy());
        key(&mut layout, KeyCode::Enter);
        wait_previewed(&mut layout, "lib/main.dart").await;
        key(&mut layout, KeyCode::Char('j'));
        key(&mut layout, KeyCode::Char('m'));

        let count = |root: &Path| {
            layout
                .workspace
                .db_for(Some(&root.to_string_lossy()))
                .list_bookmarks(&Default::default())
                .unwrap()
                .len()
        };
        assert_eq!(count(&root_b), 1, "in repo B");
        assert_eq!(count(&root_a), 0, "not in repo A");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_stacked_layout_drops_the_filters_too() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        layout.layout_mode = super::super::LayoutMode::Portrait;
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        let screen = render(&layout);
        assert!(screen.contains("Files"), "{screen}");
        assert!(!screen.contains("Tags"), "{screen}");
        // Tab walks search, Context and Files, never the hidden Filters.
        for _ in 0..6 {
            key(&mut layout, KeyCode::Tab);
            assert_ne!(layout.focus, FocusArea::FiltersPanel);
        }
        // ...and the preview, without the hidden Details: from the code, Tab
        // wraps around to the search bar.
        layout.set_focus(FocusArea::Search);
        let mut walk = Vec::new();
        for _ in 0..4 {
            key(&mut layout, KeyCode::Tab);
            walk.push(layout.focus);
        }
        assert_eq!(
            walk,
            [FocusArea::ContextPanel, FocusArea::ContentPanel, FocusArea::Main, FocusArea::Search]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_browse_search_that_would_hide_the_bookmark_is_cleared() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        layout.left_pane.search.set_query("nothing matches this");
        open_file(&mut layout, "main", "lib/main.dart").await;
        for _ in 0..6 {
            key(&mut layout, KeyCode::Char('j'));
        }
        key(&mut layout, KeyCode::Char('m'));
        assert!(layout.left_pane.search.query().is_empty());
        let listed = layout
            .left_pane
            .content_panel
            .active_panel()
            .map(|p| p.all_items().len())
            .unwrap_or_default();
        assert_eq!(listed, 1, "the new bookmark is listed");
    }

    #[test]
    fn oversized_files_are_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let big = vec![b'a'; MAX_PREVIEW_BYTES as usize + 1];
        std::fs::write(dir.path().join("data.json"), &big).unwrap();
        let file = read_file(row(&root, "data.json"));
        assert_eq!(file.content, FileContent::TooLarge(MAX_PREVIEW_BYTES + 1));
        assert!(blocker(&file).unwrap().contains("Too large"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_read_for_an_earlier_selection_is_dropped() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        wait_previewed(&mut layout, "lib/main.dart").await;

        // A read of notes.zzz starts, then the selection goes back to the
        // file already shown before it finishes.
        key(&mut layout, KeyCode::Down);
        key(&mut layout, KeyCode::Down);
        let notes = layout.selected_file_row().unwrap();
        assert_eq!(notes.path, "notes.zzz");
        layout.finder.as_mut().unwrap().pending_preview.as_mut().unwrap().1 = 0;
        layout.maybe_spawn_file_preview();
        let late_id = layout.finder.as_ref().unwrap().preview_request;
        key(&mut layout, KeyCode::Up);
        key(&mut layout, KeyCode::Up);
        assert_eq!(layout.selected_file_row().unwrap().path, "lib/main.dart");

        // Its result arrives late: dropped, main.dart stays.
        let late = read_file(notes);
        layout.on_file_preview_ready(late_id, &late);
        let shown = layout.finder.as_ref().unwrap().file.as_ref().unwrap().row.path.clone();
        assert_eq!(shown, "lib/main.dart");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn m_refuses_a_file_still_loading() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        key(&mut layout, KeyCode::Enter);
        wait_previewed(&mut layout, "lib/main.dart").await;
        for _ in 0..6 {
            key(&mut layout, KeyCode::Char('j'));
        }
        // The selection moves on; the preview still shows main.dart.
        layout.set_focus(FocusArea::Search);
        key(&mut layout, KeyCode::Down);
        assert_eq!(layout.selected_file_row().unwrap().path, "logo.dat");
        layout.set_focus(FocusArea::Main);
        key(&mut layout, KeyCode::Char('m'));
        let toast = layout.take_pending_notification().expect("toast");
        assert!(toast.message.contains("still loading"), "{}", toast.message);
        let db = layout.workspace.db_for(Some(&root.to_string_lossy()));
        assert!(db.list_bookmarks(&Default::default()).unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unchecking_a_repo_drops_its_previewed_file() {
        let root_a = git_repo();
        let root_b = git_repo();
        let mut layout = layout_on(&root_a);
        layout.workspace.set_scope(&[root_a.clone(), root_b.clone()]).unwrap();
        layout.after_scope_change();
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        let name_b = root_b.file_name().unwrap().to_string_lossy().to_string();
        type_str(&mut layout, &format!("{name_b} main"));
        key(&mut layout, KeyCode::Enter);
        wait_previewed(&mut layout, "lib/main.dart").await;
        assert_eq!(
            layout.finder.as_ref().unwrap().file.as_ref().unwrap().row.repo_root,
            root_b.to_string_lossy()
        );

        // B leaves the scope: its file goes, and `m` writes nowhere.
        layout.workspace.set_scope(std::slice::from_ref(&root_a)).unwrap();
        layout.after_scope_change();
        assert!(layout.finder.as_ref().unwrap().file.is_none());
        key(&mut layout, KeyCode::Char('j'));
        key(&mut layout, KeyCode::Char('m'));
        let count = |root: &Path| {
            Database::open(&root.join(".codemark").join("codemark.db"))
                .unwrap()
                .list_bookmarks(&Default::default())
                .unwrap()
                .len()
        };
        assert_eq!(count(&root_a), 0, "nothing written to A");
        assert_eq!(count(&root_b), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_browse_search_finishing_late_leaves_the_finder_alone() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        open_file(&mut layout, "main", "lib/main.dart").await;
        let code = |layout: &BrowserLayout| {
            layout.right_pane.steps.get_step_preview().map(|p| p.code().to_string())
        };
        let before = code(&layout);
        let request_id = layout.active_search_request;
        layout.handle_event(&Event::SearchResults { request_id, hits: Vec::new() });
        assert_eq!(layout.focus, FocusArea::Main, "focus stays in the preview");
        assert_eq!(code(&layout), before, "the file preview stays");
        assert!(layout.is_creating_bookmark());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leaving_restores_the_right_pane_tabs() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        layout.right_pane.steps.tabs.set_selected(1);
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        assert_eq!(layout.right_pane.steps.tabs.selected_index(), 0, "the code tab in the mode");
        key(&mut layout, KeyCode::Esc);
        assert_eq!(layout.right_pane.steps.tabs.selected_index(), 1, "Info again");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_nested_project_bookmarks_clean_committed_code() {
        // `pkg/.codemark/` inside a repo whose `.git` is above it.
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().to_path_buf();
        std::mem::forget(dir);
        let root = top.join("pkg");
        Database::create(&root.join(".codemark").join("codemark.db")).expect("init db");
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(root.join("lib/main.dart"), DART).unwrap();
        let repo = git2::Repository::init(&top).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("pkg/lib/main.dart")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("t", "t@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[]).unwrap();

        let mut layout = layout_on(&root);
        open_file(&mut layout, "main", "lib/main.dart").await;
        for _ in 0..6 {
            key(&mut layout, KeyCode::Char('j'));
        }
        key(&mut layout, KeyCode::Char('m'));

        let db = Database::open(&root.join(".codemark").join("codemark.db")).unwrap();
        let bookmarks = db.list_bookmarks(&Default::default()).unwrap();
        assert_eq!(bookmarks.len(), 1);
        assert_eq!(bookmarks[0].file_path, "lib/main.dart", "project-relative");
        let resolutions = db.list_resolutions(&bookmarks[0].id, 1).unwrap();
        assert!(!resolutions[0].is_dirty, "committed code is clean");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_nested_project_in_a_linked_worktree_records_its_branch() {
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        // `pkg/.codemark/` in the main checkout; `pkg/` is also in the worktree.
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().to_path_buf();
        let root = top.join("pkg");
        Database::create(&root.join(".codemark").join("codemark.db")).expect("init db");
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(root.join("lib/main.dart"), DART).unwrap();
        git(&top, &["init", "-q"]);
        git(&top, &["add", "pkg/lib/main.dart"]);
        git(&top, &["commit", "-qm", "init"]);
        let worktree = top.join(".worktrees/feature");
        git(&top, &["worktree", "add", "-q", "-b", "feature", worktree.to_str().unwrap()]);
        std::fs::write(worktree.join("pkg/lib/extra.dart"), DART).unwrap();
        git(&worktree, &["add", "pkg/lib/extra.dart"]);

        let mut layout = layout_on(&root);
        layout.launch_dir = Some(worktree.join("pkg"));
        open_file(&mut layout, "extra", "lib/extra.dart").await;
        for _ in 0..6 {
            key(&mut layout, KeyCode::Char('j'));
        }
        key(&mut layout, KeyCode::Char('m'));

        let db = Database::open(&root.join(".codemark").join("codemark.db")).unwrap();
        let bookmarks = db.list_bookmarks(&Default::default()).unwrap();
        assert_eq!(bookmarks.len(), 1);
        assert_eq!(bookmarks[0].file_path, "lib/extra.dart", "project-relative");
        assert_eq!(bookmarks[0].branch.as_deref(), Some("feature"));
    }

    #[test]
    fn a_trailing_slash_excludes_a_directory() {
        let set = exclusions(&["build/".into(), "/out/".into(), "docs/gen/".into()]);
        assert!(set.is_match("build/out.rs"), "no other `/`: at any depth");
        assert!(set.is_match("crates/x/build/out.rs"));
        assert!(!set.is_match("builder.rs"));
        assert!(set.is_match("out/a.rs"), "a leading `/` anchors to the root");
        assert!(!set.is_match("src/out/a.rs"));
        assert!(set.is_match("docs/gen/a.md"), "an inner `/` anchors to the root");
        assert!(!set.is_match("x/docs/gen/a.md"));
    }

    #[cfg(unix)]
    #[test]
    fn a_device_is_never_read() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/dev/zero", dir.path().join("zero.rs")).unwrap();
        let file = read_file(row(&dir.path().to_string_lossy(), "zero.rs"));
        assert!(matches!(file.content, FileContent::Unreadable(_)), "{:?}", file.content);
        assert!(blocker(&file).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_without_opening_it() {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(dir.path().join("pipe.rs"))
            .status()
            .expect("mkfifo");
        assert!(status.success());
        // Opening a FIFO with no writer would block this test forever.
        let file = read_file(row(&dir.path().to_string_lossy(), "pipe.rs"));
        assert_eq!(file.content, FileContent::Unreadable("not a regular file".into()));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_read_only_inside_the_repo() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.rs"), "fn secret() {}").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.rs"), "fn f() {}").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.rs"), dir.path().join("out.rs"))
            .unwrap();
        std::os::unix::fs::symlink("real.rs", dir.path().join("in.rs")).unwrap();
        let root = dir.path().to_string_lossy().to_string();

        let out = read_file(row(&root, "out.rs"));
        assert_eq!(out.content, FileContent::Unreadable("it points outside the repository".into()));
        assert_eq!(read_file(row(&root, "in.rs")).content, FileContent::Text("fn f() {}".into()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unchecked_repos_row_is_not_previewed() {
        let root_a = git_repo();
        let root_b = git_repo();
        let mut layout = layout_on(&root_a);
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        // A row of B (as a list still on screen before B's listing would
        // arrive) is queued while B isn't checked.
        let finder = layout.finder.as_mut().unwrap();
        finder.preview_request = 0;
        finder.pending_preview = Some((row(&root_b.to_string_lossy(), "lib/main.dart"), 0));
        layout.maybe_spawn_file_preview();
        let finder = layout.finder.as_ref().unwrap();
        assert!(finder.pending_preview.is_none(), "the queued read is dropped");
        assert_eq!(finder.preview_request, 0, "no read was started");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn m_reloads_a_file_changed_since_the_preview() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        open_file(&mut layout, "main", "lib/main.dart").await;
        for _ in 0..6 {
            key(&mut layout, KeyCode::Char('j'));
        }
        let edited = format!("// edited\n{DART}");
        std::fs::write(root.join("lib/main.dart"), &edited).unwrap();

        key(&mut layout, KeyCode::Char('m'));
        let db = layout.workspace.db_for(Some(&root.to_string_lossy()));
        assert!(db.list_bookmarks(&Default::default()).unwrap().is_empty(), "nothing written");
        assert!(layout.is_creating_bookmark(), "still in the mode");

        // The preview reloads the file as it is now; `m` then bookmarks it.
        wait_shown(&mut layout, |file| file.content == FileContent::Text(edited.clone())).await;
        for _ in 0..7 {
            key(&mut layout, KeyCode::Char('j'));
        }
        key(&mut layout, KeyCode::Char('m'));
        assert!(!layout.is_creating_bookmark());
        let db = layout.workspace.db_for(Some(&root.to_string_lossy()));
        let bookmarks = db.list_bookmarks(&Default::default()).unwrap();
        assert_eq!(bookmarks.len(), 1);
        assert!(bookmarks[0].query.contains("Greeter"), "{}", bookmarks[0].query);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn i_offers_nothing_while_a_new_file_loads() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        type_str(&mut layout, "zzz");
        wait_previewed(&mut layout, "notes.zzz").await;
        // notes.zzz has no grammar, but nothing names it: no `I` target.
        assert_eq!(layout.finder_missing_grammar(), Some(None));
        // A shown file with a named missing grammar answers it...
        let finder = layout.finder.as_mut().unwrap();
        let file = finder.file.as_mut().unwrap();
        file.row.grammar = GrammarStatus::Missing { language: Some("zzlang".into()) };
        finder.rows.iter_mut().find(|r| r.path == "notes.zzz").unwrap().grammar =
            file.row.grammar.clone();
        assert_eq!(layout.finder_missing_grammar(), Some(Some("zzlang".into())));
        // ...until the selection moves to another file still loading.
        // (Clearing the query selects the first file, lib/main.dart.)
        for _ in 0..3 {
            key(&mut layout, KeyCode::Backspace);
        }
        assert_ne!(layout.selected_file_row().unwrap().path, "notes.zzz");
        layout.finder.as_mut().unwrap().pending_preview = None;
        assert_eq!(layout.finder_missing_grammar(), Some(None));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leaving_keeps_the_browse_preview_cursor() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        // A bookmark shown in browse mode, its cursor moved off the range.
        open_file(&mut layout, "main", "lib/main.dart").await;
        for _ in 0..6 {
            key(&mut layout, KeyCode::Char('j'));
        }
        key(&mut layout, KeyCode::Char('m'));
        assert!(!layout.is_creating_bookmark());
        let cursor = |layout: &BrowserLayout| {
            layout.right_pane.steps.get_step_preview().and_then(|p| p.cursor_position())
        };
        key(&mut layout, KeyCode::Char('j'));
        key(&mut layout, KeyCode::Char('j'));
        let before = cursor(&layout);

        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        key(&mut layout, KeyCode::Esc);
        assert!(!layout.is_creating_bookmark());
        assert_eq!(cursor(&layout), before, "the cursor is where it was");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_theme_change_in_the_mode_reaches_the_restored_preview() {
        let root = git_repo();
        let mut layout = layout_on(&root);
        key(&mut layout, KeyCode::Char('f'));
        wait_indexed(&mut layout).await;
        // Settings re-themes the live preview while the finder is open.
        let new_theme = std::sync::Arc::new(
            (**layout.right_pane.steps.get_step_preview().unwrap().theme()).clone(),
        );
        layout.right_pane.steps.get_step_preview_mut().unwrap().set_theme(new_theme.clone());
        key(&mut layout, KeyCode::Esc);
        let restored = layout.right_pane.steps.get_step_preview().unwrap().theme();
        assert!(std::sync::Arc::ptr_eq(restored, &new_theme), "the new theme, not the saved one");
    }
}
