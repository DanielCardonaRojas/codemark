# Demo Gallery

Animated walkthroughs of the Codemark TUI. They live here instead of inline in the
README because each GIF is full-resolution and runs to several megabytes.

Every clip is recorded from the real binary against a curated fixture knowledge
base: bookmarks and collections seeded into a pinned checkout of this repo, so
the previews show real source. See
[screenshots/README.md](../../screenshots/README.md) if you want to regenerate
them.

---

## Guided tour

Browse collections with the arrow keys, open one with `Enter`, and step through
its bookmarks with `→`. On a step, `]` flips between the Steps (code) / Info /
Query preview tabs. The Query tab shows the stored tree-sitter query that
finds the bookmark again, syntax-highlighted with tree-sitter using the same
color theme as the code. The fixture includes one **Drifted** step, whose code
changed after it was bookmarked, and one **Broken** bookmark, whose function
was removed. That way you see how health shows up, not just the happy path.

![Animated tour of the Codemark TUI](../../screenshots/images/codemark_tui_demo.gif)

---

## Comments — agents and people

Comments point at specific lines inside a bookmark, and each has its own
structural anchor, so it follows that code when the file changes. An agent can
leave one from the CLI:

```bash
codemark comment add <bookmark> --range 24-25 --created-by claude \
  --body "This compiles the query on every call. Cache compiled queries per language?"
```

Open the bookmark in the TUI and the agent's comment sits right under the lines
it's about. With the code preview focused:

- `n` / `N` jump to the next / previous comment.
- `r` replies to the comment under the cursor.
- `c` comments on the line under the cursor (press `v` first to select a
  range).
- `E` edits your latest comment in the thread.
- `d` deletes the thread, after asking first.
- `Ctrl+S` saves a draft and `Esc` cancels it.

There are two ways to show comments. **Inline** (the default) opens each thread
in the code, right below the lines it points at. **Side by side** puts the
threads in a column next to the code, each lined up with its line, so the code
stays together. With the preview focused, `+` cycles the layouts: full width,
then side by side, then preview only, then back to the split. `-` goes the other
way.

![Codemark TUI anchored comments](../../screenshots/images/codemark_tui_comments.gif)

---

## Find in the preview

With the right pane focused, `/` searches the preview the way vim does. Every
match lights up as you type, and `Enter` keeps the search. `n` / `N` then jump
to the next / previous match, wrapping around, and move the code cursor onto
it. Matching ignores case unless the query has a capital letter. `Esc` leaves
cursor mode first, then clears the search.

It works on whatever the preview shows: a step's code, its Info tab, or a
collection's overview. On a list pane, `/` still filters the list instead (see
[Filtering pane contents](#filtering-pane-contents)).

![Codemark TUI find in the preview](../../screenshots/images/codemark_tui_preview_find.gif)

---

## Bookmark a file from the finder

You don't need an agent or the CLI to make a bookmark. Press `f` and the left
pane becomes a file finder. The search bar fuzzy-matches every file git tracks,
and the characters your query matched are highlighted. The list narrows as you
type, and the selected file shows in the preview. `↑` / `↓` move through the
list, and `Enter` moves into the preview.

In the preview, move the cursor into a function or type (`/` finds it quickly)
and press `m`. Codemark bookmarks the code around the cursor, or the lines you
selected with `v`. It then leaves the finder and opens the new bookmark on the
Bookmarks tab, so `c` can start a comment right away. `Esc` steps back from the
preview to the search bar, and then out of the finder.

Files with no installed grammar are still listed and marked `no grammar`. Their
preview explains how to install one. The `[tui].finder_exclude` setting hides
more files with gitignore-style globs.

![Codemark TUI bookmark creation from the file finder](../../screenshots/images/codemark_tui_file_finder.gif)

---

## Comments beside the code

The side-by-side layout gives comment threads a rail of their own to the right
of the code. The code stays in one piece, and each thread lines up with the
lines it points at, so a conversation reads next to its code. The code and the
rail scroll together as one viewport.

With a step open and the preview focused, `+` switches to the rail and `-`
switches back to inline threads. Everything from the inline layout still works
there: `n` / `N` walk the threads, `r` replies, `c` starts a thread on the line
under the cursor, and `Ctrl+S` saves the draft.

![Codemark TUI comment threads beside the code](../../screenshots/images/codemark_tui_side_comments.gif)

---

## Settings

Press `,` to open the Settings overlay, then move across its tabs with `]` / `[`
(Configuration → Theme → About). The Theme tab previews each color scheme as you
scroll through it with `j` / `k`.

![Codemark TUI settings overlay](../../screenshots/images/codemark_tui_settings.gif)

---

## Search — full-text & semantic

Press `s` to focus the search bar, type a query, and hit `Enter` to run it (focus
then moves to the results). With the bar focused, `Ctrl+S` switches between two
modes: **FTS** (SQLite full-text, matches exact terms) and
**Semantic** (local vector embeddings, matches by meaning, no API key). Semantic
mode handles intent-style questions like *"where do we resolve a bookmark after the
code moves"*; it's slower, so you'll see a brief loading spinner. `Esc` in the
search bar clears the query.

![Codemark TUI full-text and semantic search](../../screenshots/images/codemark_tui_search.gif)

---

## Filtering pane contents

This is separate from search. Press `/` to filter the **focused pane's** visible
list; it narrows as you type, no `Enter` needed. Each pane keeps its own filter —
the Bookmarks pane and the Tags pane don't share one — and `Esc` clears the
active filter.

![Codemark TUI pane filtering](../../screenshots/images/codemark_tui_filter.gif)

---

## Resizing & cycling layouts

The dashboard isn't a fixed three-pane grid. Focus a pane with its number key
(`1`–`5`), then grow it with `+` and shrink it with `-`. The preview and details
panes cycle through their own sizes on each press, so you can go from the default
split to a full-width preview and back without touching your mouse.

- `4` focuses the preview pane; `+` cycles it through full-width and
  preview-only, then back to the regular split.
- `5` focuses the details pane; `+` grows it to fill the right side, then the
  whole screen.
- `3` focuses the bookmarks pane; `+` widens the left side until it takes over the
  window.

![Codemark TUI layout resizing](../../screenshots/images/codemark_tui_layout.gif)

---

## Single-column layout

In a narrow split, say next to your editor or an agent, the dashboard stacks its
two columns: the lists on top and the preview below. Sections you're not using
fold down to a one-line title bar, so whichever has focus gets the room. Every
key works as it does in the wide layout. The side-by-side comments layout is
skipped here, because a narrow terminal has no room for a rail.

The `[tui].layout` setting picks the arrangement. `auto`, the default, stacks
the columns when the terminal is narrower than 100 columns and at least 24 rows
tall. `portrait` always stacks them, and `landscape` never does.

```toml
[tui]
layout = "auto"   # or "portrait" / "landscape"
```

![Codemark TUI single-column layout](../../screenshots/images/codemark_tui_single_column.gif)

---

## Moving a collection to another branch

A collection belongs to a branch. When the work it describes moves to another
branch, take the collection along. On the Collections tab, `m` moves the
selected collection and `c` copies it. Both open a branch picker: type to filter
the branches, then press `Enter` to pick one.

Codemark checks the collection against the branch's latest commit before writing
anything. The confirmation says how many steps match and lists any it would
leave out. A copy is named `<collection>-<branch>`, and the original stays where
it was. From the CLI, `codemark tour move` and `codemark tour copy` do the same.

![Codemark TUI moving a collection to another branch](../../screenshots/images/codemark_tui_move_collection.gif)
