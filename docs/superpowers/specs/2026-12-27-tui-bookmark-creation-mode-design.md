# TUI bookmark creation mode and collection-membership marker

Date: 2026-12-27
Status: Part 2 implemented (#393); Part 1 (#392) not yet.

> **Key change while implementing Part 2:** the bookmark key is **`m`**, not `b`.
> In the code preview `b` is already the vim back-a-word motion while the
> column cursor or a visual selection is active, which is exactly when a
> range is being picked. `m` (vim's "set mark") is free there. Read every `b`
> below as `m`.

## Problem

1. The TUI has no way to create a bookmark from scratch. The only path is the
   comment flow (#389), which offers a bookmark when a comment targets code
   outside the current bookmark.
2. The Bookmarks list doesn't show which bookmarks belong to a collection and
   which are orphaned (in no collection).

## Goals

- From anywhere in the TUI, fuzzy-find a tracked file across all checked
  repos, preview it live, and bookmark any location in it.
- After creating the bookmark, land on it ready to start a comment thread.
- Mark every bookmark row with its collection membership.

## Non-goals

- Adding the new bookmark to a collection. Bookmarks from the finder are
  always standalone; adding one to a collection is a separate step.
- Untracked files. The finder lists only files in the git index.
- A filter that narrows the Bookmarks list to orphans. Add it later if people
  ask for it.
- Creating several bookmarks in one pass. Creating a bookmark leaves the mode.
  Pressing `f` again starts the next one.

## Delivery

Two independent PRs:

1. **Collection-membership marker** (small).
2. **Bookmark creation mode.**

---

## Part 1: Collection-membership marker

### Behavior

- Each row in the Bookmarks list shows `󰉋 N` when the bookmark is in N ≥ 1
  collections, or a dimmed `orphan` tag when it is in none.
- The Details pane for a bookmark lists the names of the collections it is in.

### Components

- `CollectionRepo::membership_counts() -> Result<HashMap<String, usize>>`
  (`codemark-core`): one `SELECT bookmark_id, COUNT(*) FROM
  collection_bookmarks GROUP BY bookmark_id` per list build. It is never
  queried per row.
- `bookmark_to_panel_item` and `bookmark_to_panel_item_cached`
  (`browser/tabbed_panel.rs`) take a `collections: usize` and render the
  marker. In multi-repo mode the counts come from each bookmark's own repo DB.
- Details pane: a "Collections" line with the names, read when the details
  are loaded.

### Testing

- `membership_counts` with 0, 1 and several collections, including one
  bookmark in two collections.
- Row rendering: `󰉋 N` vs `orphan`.
- Details lists collection names.
- Update the affected snapshots. They need the `semantic` feature, so never
  commit `.snap.new` files.

---

## Part 2: Bookmark creation mode

### Behavior

`f` (global, outside text input) switches the left pane into **bookmark
creation mode**:

| Section | Browse mode | Creation mode |
|---|---|---|
| Search bar | FTS / Sem, `Enter` runs the search | Fuzzy file filter, no mode label, narrows live, focused when the mode starts |
| Repos panel | Repos / Owners / Auth | Kept. Checking or unchecking repos re-indexes the file list |
| Tags / Branches | shown | Hidden; its rows go to the file list |
| Content panel | Bookmarks / Collections / Tours | **Files** list |
| Right pane | bookmark or step preview | Live preview of the selected file: one "File" tab, no Info/Query tabs, no Details pane |

The Files list holds every file in the git index of every checked repo,
except a built-in exclusion list (images, fonts, audio/video, archives, office
documents, compiled code, databases, lockfiles, `.codemark/`) and the glob
patterns of `[tui] finder_exclude`, which the global config and each repo's
`.codemark/config.toml` add to (gitignore-style, case-insensitive). Each row
shows:

- the repo-relative path,
- a repo tag when more than one repo is checked,
- a dimmed `no grammar` tag (naming the language, e.g. `swift`, when the
  cached grammar registry knows the extension) when no installed grammar
  parses the file.

### Keys

| Key | Where | Action |
|---|---|---|
| `f` | browse mode | Enter creation mode, focus the search bar |
| typing | search bar | Re-rank the list live (empty query lists files sorted by path) |
| `↑` / `↓`, `Ctrl+N` / `Ctrl+P` | search bar | Move the list selection without leaving the bar |
| `Tab` / `Shift+Tab` | left pane | Cycle the search bar, Repos and the Files list, as in browse mode (`j` / `k` move in the list) |
| `Enter` | search bar or list | Focus the preview |
| `v`, cursor keys, `/` | preview | Same as today: visual range, cursor, find |
| `b` | preview | Create the bookmark (see below) |
| `I` | preview, missing grammar | Open Settings › Languages with the language selected |
| `Esc` | preview | Back to the search bar |
| `Esc` | search bar or list | Leave the mode; browse mode is restored as it was. The finder query is discarded |

`b` creates a bookmark from the **visual range** if one is set, otherwise
from the **cursor position** (a zero-width range). Query generation widens
either to the nearest node it can express, usually the enclosing function or
type for a cursor.

### After `b`

1. The bookmark is created standalone in the DB of the file's repo.
2. The left pane leaves creation mode and switches to the Bookmarks tab. Any
   search query, list filter or tag/branch filter that would hide the new
   bookmark is cleared.
3. `BrowserLayout::navigate(&Route::Bookmark(id))` opens it, with focus on the
   code preview and the cursor in the bookmark's range, so `c` starts a
   comment thread right away.
4. Toast: "Bookmarked `<summary>`", or "Already bookmarked" when an identical
   bookmark was reused.

### Architecture

**Core (`codemark-core`)**

- `git::files::tracked_files(repo_root: &Path) -> Result<Vec<String>>`:
  repo-relative paths from `git2::Repository::index()`, skipping submodule
  entries (gitlinks). No subprocess.
- `engine::new_bookmark::create_from_source` (#389): reused unchanged.

**TUI (`codemark-tui`)**

- `browser/file_finder.rs` (new): `FileFinder` holds the indexed rows
  `{ repo_root, path, grammar: GrammarStatus }` where
  `GrammarStatus = Installed | Missing { language: Option<String> }`. It ranks
  them with `nucleo-matcher` (pure Rust, no TLS or C dependencies, so it keeps
  the rustls-only/musl invariant) and builds the Files `Panel` items. It also
  holds the current index generation.
- `LeftPane` gets `mode: LeftMode { Browse, CreateBookmark }`. In
  `CreateBookmark`, `render`, the stacked (portrait) and squashed layouts, and
  focus cycling skip `filters_panel` and draw the finder panel in place of
  `content_panel`. Browse-mode panels aren't touched while the mode is active,
  so leaving restores them exactly.
- `SearchBar` gets a file-filter state: no FTS/Sem label, no `Enter`-to-run.
  Each change to the query is reported so the finder re-ranks.
- `PreviewPayload` gets a plain-file variant:
  `File { repo_root, path, source, language: Option<Language>, missing: Option<GrammarHint> }`.
  It loads through the existing debounced, sequenced preview path
  (`pending_preview`, `preview_seq`, `PREVIEW_DEBOUNCE_TICKS`), keyed by
  `(repo_root, path)` instead of a bookmark id.
- `CodePreview` handles `b` only while showing a finder file. It converts the
  visual range or the cursor to a byte range in the source **as displayed** and
  emits a create-bookmark action for `BrowserLayout`.
- Tracing: a new `codemark::finder` target (indexing, ranking, file preview,
  creation). Document it in CLAUDE.md's subsystem table.

### Data flow

1. **Enter mode.** Set `mode = CreateBookmark`, focus the bar, show "Indexing
   files…". Spawn a background task that runs `tracked_files` for each checked
   repo and tags each path's `GrammarStatus` (`Language::from_extension`, then
   the cached registry index for a missing grammar's name). It returns
   `FinderIndexed { generation, rows }`. Results with an older generation are
   dropped (the guard pattern from `CollectionStepsResolved`).
2. **Type.** Re-rank in memory and rebuild the list. When the selection
   changes, queue a debounced preview request.
3. **Preview (background).** Read `<repo_root>/<path>` from the working tree.
   Check for binary content (a NUL byte in the first 8 KB). Resolve the
   language. Results that are no longer the active request are dropped.
4. **`b` (on the UI thread, like the comment flow's offer-bookmark).** One
   parse and one insert: call `create_from_source` on
   `workspace.db_for(repo_root)` with `source` = the displayed text,
   `commit_hash` = HEAD, `is_dirty` = whether the displayed text differs from
   the file at HEAD, `branch: None`, `collection: None`, `created_by` = the
   comment author (`CODEMARK_IDENTITY_NAME`, else git `user.name`, else
   `user`), and `repo_id` from the DB's repo row for that root. Then handle
   it as in "After `b`".
5. **Repo set changes while in mode.** Bump the generation and re-index.

### Errors

Every failure keeps the user in creation mode with the preview intact.

| Case | Behavior |
|---|---|
| Repo isn't a git repo, or the index can't be read | Skip its files and log `warn!`. If no repo yields files: "No tracked files in the checked repos" |
| File in the index but deleted on disk | Preview: "File not found on disk"; `b` is disabled |
| Binary or non-UTF-8 file | Preview: "Binary file"; `b` is disabled |
| Missing grammar | Banner: "No `<lang>` grammar installed — press `I` to install it" (or "No grammar for `.<ext>` — see `codemark languages add --help`" when the registry doesn't know the extension). `b` gives a toast with the same hint. After `I` installs the grammar, the preview reloads through the grammars-changed hook |
| `AmbiguousQuery` | Toast: "Can't tell this apart from a look-alike: select a narrower range with `v`" |
| Query generation fails (no enclosing node) | Toast: "Nothing to bookmark here: move into a function or type, or select a range" |
| DB / write-lock error | Error toast |
| Identical bookmark already exists | Reused (`is_new: false`); navigate as usual, toast "Already bookmarked" |

### Testing

- **Core:** `tracked_files` on a temp repo with tracked, untracked, ignored,
  submodule and deleted-but-indexed files.
- **`FileFinder`:** ranking; empty query sorted by path; multi-repo tags;
  `GrammarStatus` tagging; the generation guard dropping a stale
  `FinderIndexed`.
- **`BrowserLayout` async tests:**
  - `f` enters the mode, hides the filters panel and focuses the bar.
  - `↑`/`↓` while typing move the selection and queue a debounced preview.
  - `Esc` steps back one level and browse mode is restored unchanged.
  - `b` at the cursor and `b` with a visual range each create a bookmark,
    leave the mode, select the bookmark on the Bookmarks tab and focus the
    preview.
  - A filter that would hide the new bookmark is cleared.
  - `b` on a missing-grammar file is blocked with the hint.
  - Multi-repo: the bookmark lands in the DB of the file's repo.
- **Snapshots:** creation-mode layout (regular and stacked).
- **Docs:** `docs/guide/keybindings.md` gets a "Creating bookmarks" section
  with the keys above, plus a note on the membership marker.
