# Keybindings & the Dashboard

Codemark ships a native, keyboard-driven dashboard (`codemark tui`) in the style
of `lazygit`. It's a two-pane browser: a **left sidebar** (40%) with search,
context, filters, and content; and a **right main pane** (60%) with an overview,
steps, a code preview, and details.

> Requires a [Nerd Font](https://www.nerdfonts.com/) — the dashboard uses glyph
> icons throughout.

## Layout

```mermaid
flowchart LR
  subgraph Left["LeftPane — 40%"]
    SB["Search"] --> CTX["Context: Repos / Owners / Auth"]
    CTX --> FLT["Filters: Tags / Branches"]
    FLT --> CNT["Content: Bookmarks / Collections / Tours"]
  end
  subgraph Right["RightPane — 60%"]
    OV["Overview (markdown)"] --> STP["Steps: Steps / Info / Query"]
    STP --> CP["Code preview + pager"]
    CP --> DT["Details: Details / Comments"]
  end
  Left -- "+ / - resize, 1-5 focus" --> Right
```

Each pane is a `TabbedPanel`; switch its tabs with `[` / `]`. The left content
panel has three tabs (Bookmarks / Collections / Tours); the right has a steps
panel (Steps / Info / Query) and a details panel (Details / Comments).

## Opening a collection or layout on launch

`codemark tui` accepts startup flags so you (or an agent, or a script) can jump
straight to the right place instead of navigating there:

```bash
codemark tui --collection login-flow                  # enter a collection's steps
codemark tui --layout code                            # start in a layout
codemark tui -c login-flow -l code                    # this collection, this layout
```

`--collection`/`-c` takes the exact collection name and opens it exactly as
selecting it on the Collections tab and pressing `Enter` would. If no collection
by that name exists, the dashboard opens normally and shows an error toast.

`--layout`/`-l` picks one of the pane arrangements you can otherwise reach with
`+` / `-`:

| Layout | What you see |
|--------|--------------|
| `default` | Sidebar and preview side by side |
| `list` | The content list at full width |
| `preview` | Code, pager and details at full width |
| `code` | Code and pager only, at full width |
| `details` | The details pane (notes, comments) full screen |

Run `codemark tui --help` for the full list.

## Global keys

These work from anywhere (except while typing in the search bar, unless noted):

| Key | Action |
|-----|--------|
| `1`–`5` | Jump to pane (matches the `[N]` border badge) |
| `Tab` / `Shift+Tab` | Cycle focus between the panes of a column |
| `←` / `→` | Move focus to the other column, back to the pane it last had focused (while an entered collection with more than one step shows its pager, they page the steps instead; use `Esc` or a pane number to go back) |
| `[` / `]` | Previous / next tab within the focused panel |
| `+` / `=` | Grow the focused pane |
| `-` / `_` | Shrink the focused pane |
| `q` | Quit |
| `Ctrl+C` | Quit from anywhere (lazygit-style) |
| `Esc` | Back / cancel / clear search / clear filter |
| `?` | Toggle the context-aware keybindings help overlay |
| `,` | Toggle the settings overlay |
| `s` | Focus the search bar |
| `f` | Create a bookmark: find a file, then bookmark code in it (see [Creating bookmarks](#creating-bookmarks)) |
| `/` | Filter the focused list; on the right pane, find in the preview (see [Find in the preview](#find-in-the-preview)) |

### Live updates

The dashboard notices when another process (the CLI, or an agent using the
codemark skill) writes to an open repo's database, and rebuilds its lists within
about a second. You don't need to switch focus away and back. It checks SQLite's
`PRAGMA data_version`, which is a cheap in-memory read. When that moves, it reads a
trigger-maintained `content_version` counter, so writes to tables no view shows
(such as agent-session heartbeats) don't cause a rebuild. A burst of writes
rebuilds once, and the reload waits while you type in a dialog or the search bar,
or press keys, so lists never shift under your cursor. Changes that aren't
database writes, such as a branch switch, a grammar install or a login, are
picked up when the terminal regains focus.

## Content & action keys

| Key | Action |
|-----|--------|
| `Enter` | Activate / open the selected item |
| `Space` | Toggle selection (no focus move) |
| `o` | Open the selected bookmark in your configured editor |
| `Ctrl+O` | Copy bookmark ID (in Content) / copy markdown (in Info) |
| `H` | Heal — all bookmarks in the list (Content) / the current one (Main) |
| `d` | Delete (with a confirm dialog) |
| `c` | Copy the selected collection to another branch (opens the branch picker) |
| `m` | Move the selected collection to another branch (opens the branch picker) |
| `S` | Cycle sort order (Bookmarks / Collections) |
| `p` | Pull a remote tour / refresh |
| `P` | Push collections to a remote `codetours` server (when logged in) |

## Vim motions (delegated to child panes)

| Key | Where | Action |
|-----|-------|--------|
| `j` / `↓` | lists, code, markdown | Move down (wraps) |
| `k` / `↑` | lists, code, markdown | Move up (wraps) |
| `J` / `K` | global | Scroll the visible preview by 5 lines |
| `h` / `←` | right pane | Previous step in a collection (`←` only while the step pager shows: more than one step, details not expanded) |
| `l` / `→` | right pane | Next step in a collection (`→` likewise) |
| `n` / `N` | markdown | Focus next / previous link (next / previous match while a `/` search is active) |
| `}` / `{` | markdown | Focus next / previous link, always |
| `Enter` | markdown | Open the focused link |
| Click | markdown | Open the link under the pointer |

::: tip No `gg` / `G` / `Ctrl-d` / `Ctrl-u`
The motion set is intentionally small: `j`/`k`/`J`/`K` plus the step nav
`h`/`l`. Capital `J`/`K` scroll the preview so they never collide with lowercase
list navigation.
:::

## Creating bookmarks

Press `f` to bookmark code in any file. The left pane switches to bookmark
creation mode: the search bar becomes a file filter (it has no FTS/Sem modes),
the Tags/Branches panel goes away and the content list becomes a **Files** list.
The list holds every file git tracks in the checked repos, except files
nobody bookmarks: images, fonts, media, archives, office documents, compiled
code, databases, lockfiles and `.codemark/`. Add your own patterns with
`[tui] finder_exclude` (see [Configuration](./configuration.md#tui)). With more than one
repo checked, each row shows its repo, and typing a repo's name narrows the
list to it. The right pane previews the selected file as you move, showing
only its code: a single **File** tab, without the Info and Query tabs or the
Details pane. If you had the preview full screen, `Esc` brings that back.

| Key | Where | Action |
|-----|-------|--------|
| type | search bar | Narrow the Files list (fuzzy, as you type) |
| `↑` / `↓`, `Ctrl+N` / `Ctrl+P` | search bar | Move the Files list selection without leaving the bar |
| `Tab` / `Shift+Tab` | anywhere in the left pane | Cycle the search bar, Repos and the Files list (`j` / `k` move in the list; `s` or `/` go back to the bar) |
| `Enter` | search bar or Files list | Move into the previewed file |
| `v`, `Enter`, cursor keys, `/` | preview | Select a range, toggle the column cursor, find, as when commenting |
| `m` | preview | Bookmark the selected range, or the function or type around the cursor |
| `I` | preview | Install the grammar the file needs |
| `Esc` | preview | Back to the search bar |
| `Esc` | search bar or Files list | Leave the mode; browse mode comes back as it was |

The bookmark is created standalone (in no collection) in the repo the file
belongs to. The TUI then leaves the mode, opens the bookmark on the Bookmarks
tab and focuses its code, so `c` starts a comment right away. It clears any
search or filter that would hide the new bookmark. Pressing `f` again starts
the next bookmark. If an identical bookmark already exists, it is reused.

A file with no installed grammar is still listed, tagged `no grammar` (or `no
<language> grammar` when the grammar registry knows its extension). The preview's header
says how to install the grammar, and `m` stays blocked until you do. Binary
files and files that are tracked but deleted on disk can't be bookmarked
either.

## Commenting in the code preview

Comments are anchored to the code they talk about and shown inline, under
that code. A comment can only target code inside the bookmark's enclosing
function or type. Press `c` on code outside it and the TUI offers to bookmark
that code instead (its enclosing function or type, added to the collection
after the current step), then opens the draft on the new bookmark.

| Key | Action |
|-----|--------|
| `c` | Comment on the code under the cursor: the selected range, else the node at the cursor column, else the whole line |
| `v` | Start (or end) a range selection, as in vim; `Esc` ends it |
| `Enter` | Toggle the column cursor without selecting |
| `h` / `l`, `j` / `k` | Move the column cursor; with `v`, extend the selection |
| `w` / `b` / `e` | Next word / previous word / end of word (column cursor only) |
| `0` / `^` / `$` | Line start / first non-blank / last character (column cursor only) |
| `r` | Reply to the comment the cursor is on |
| `E` | Edit your latest comment in the thread under the cursor |
| `d` | Delete the thread under the cursor, with its replies (asks first) |
| `a` | Send the thread under the cursor to a running agent session, picked from a list |
| `z` / `Z` | Fold the comment under the cursor / fold all comments |
| `n` / `N` | Next / previous comment (next / previous match while a `/` search is active) |
| `}` / `{` | Next / previous comment, always |

In the comment draft, `Ctrl+S` saves and `Esc` cancels. Typing `@` lists the
agents a mention can reach: `↑`/`↓` choose, `Tab` or `Enter` insert the name,
`Esc` closes the list. See [Live Agent Threads](./live-agent-threads.md).

Selecting with `v` gives the most precise anchor: the comment points at the
smallest node covering the selection. The selection must stay inside the
bookmark's enclosing function, method or class.

## Find in the preview

With the right pane focused, `/` searches the preview (code, Info, overview or
details) the way vim does: matches are highlighted as you type, `Enter` keeps
the search. Each `/` starts a fresh query. Matching ignores case unless the query has a capital
letter.

| Key | Action |
|-----|--------|
| `/` | Start typing a search; `Enter` keeps it, `Esc` drops it |
| `n` / `N` | Next / previous match, wrapping (moves the code cursor onto it) |
| `}` / `{` | Next / previous comment or link, still reachable mid-search |
| `Esc` | Leave visual / cursor mode first, then clear the search |

Without an active search, `n` / `N` go back to comments and links.

## Search

Press `s` (or `Enter` in the search bar) to search. The search bar shows a
`[ FTS | Sem ]` segmented control. Toggle modes with `Ctrl+S` (semantic builds
only). A Braille spinner indicates while semantic search runs; results are
capped at 20.

- **FTS** — substring search across notes, context, tags, and file paths.
- **Sem** — semantic search by meaning (local vector embeddings).

`Esc` clears the query and drops any in-flight results.

## Copying and moving collections between branches

`c` (copy) and `m` (move) on the Collections tab open a **branch picker**, the
TUI version of `codemark tour copy` / `tour move`:

- Type to filter branches. Substring matches rank first, then subsequence
  matches (`qsc` finds `query-summary-cleanup`). `↑`/`↓` or `Ctrl+P`/`Ctrl+N`
  move the selection, `Ctrl+U` clears the filter, `Esc` cancels.
- Common branches are pinned under **Common**: the default branch (`origin/HEAD`),
  `main`/`master`/`develop`/`dev`/`trunk`, and the current branch. With an empty
  filter, `Enter` picks the detected default branch (`origin/HEAD`, else `main`,
  else `master`). If that isn't the branch you want, type its name or move the
  selection first. Remote-only branches are listed by their short name.
- The collection is planned against the branch's committed tip. If nothing
  matches (or the branch can't be read), a notification says why and nothing is
  written. Otherwise a confirmation dialog shows how many steps match and which
  ones will be left out. Their bookmarks are kept.
- A copy is named `<collection>-<branch>`, with `-2`, `-3`… added if that name is
  taken.

## Overlays

- **`?` Help** — a context-aware cheat-sheet of the keys relevant to your current
  focus, with priority bands (pinned actions always show).
- **`,` Settings** — a modal with three tabs: **Configuration** (paths, db,
  model, theme), **Theme** (live-preview and persist), and **About**. Navigate
  with `j`/`k`, switch tabs with `[`/`]`, save with `Enter`, close with `Esc` or
  `,` (closing without saving reverts the theme).

## Mouse support

Click to focus and select list items; scroll to navigate panes. Confirm dialogs
(`d` deletes) also respond to mouse.

A horizontal scroll (trackpad swipe or tilt wheel) over the code preview moves
it sideways, 6 columns per notch, until the longest line's end is in view. With
the column cursor on (`Enter` in the preview), the cursor moves along with the
view so it stays on screen, as in neovim.
