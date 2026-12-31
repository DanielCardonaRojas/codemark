<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="codemark_dark_logo.png">
    <source media="(prefers-color-scheme: light)" srcset="codemark_light_logo.png">
    <img src="codemark_light_logo.png" alt="Codemark logo" width="400">
  </picture>
</div>

<div align="center">

[![Latest release](https://img.shields.io/github/v/release/DanielCardonaRojas/codemark?label=release&color=success&sort=semver)](https://github.com/DanielCardonaRojas/codemark/releases/latest)
[![CI](https://github.com/DanielCardonaRojas/codemark/actions/workflows/test.yml/badge.svg)](https://github.com/DanielCardonaRojas/codemark/actions/workflows/test.yml)
[![license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.85+-orange.svg)](https://www.rust-lang.org)
[![agent-ready](https://img.shields.io/badge/agent-ready-blueviolet)](#-use-it-with-your-agent)

**Native on**
&nbsp;<a href="#-installation"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/install/apple.svg"><img src="docs/install/apple-light.svg" width="28" alt="macOS"></picture></a>
&nbsp;<a href="#-installation"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/install/linux.svg"><img src="docs/install/linux-light.svg" width="28" alt="Linux"></picture></a>
&nbsp;<a href="#-installation"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/install/windows.svg"><img src="docs/install/windows-light.svg" width="28" alt="Windows"></picture></a>

</div>

**Codemark** bookmarks code by structure, not by line number. A `file:line`
reference breaks the moment you add a newline above it; Codemark uses
[tree-sitter](https://tree-sitter.github.io/tree-sitter/) to remember *what* you
marked (a function, a block, a type) and anchors the bookmark to that named
structure, so it still points at the right place after you refactor or reformat
around it.

That durability is what makes it useful for long agent sessions, code audits, and
keeping track of things you want to find again.

---

## 📑 Table of Contents

- [Use It With Your Agent](#-use-it-with-your-agent)
- [Native Dashboard (TUI)](#-native-dashboard-tui)
- [Features](#-features)
- [Installation](#-installation)
- [Quick Start](#-quick-start)
- [Supported Languages](#-supported-languages)
- [Customizing Markdown Output](#-customizing-markdown-output)
- [Documentation](#-documentation)
- [Built With](#-built-with)
- [License](#-license)

---

## ⚡ Use It With Your Agent

Codemark ships with a skill you can install into your coding agent. Once it's in,
the agent knows how to create and recall structural bookmarks on its own, so the
context it built up in one session is still there in the next, instead of being
rebuilt from scratch every time.

```bash
codemark install-skill --agent claude --scope user
```

Running your agent in a sandbox? `CLAUDE_CONFIG_DIR` is honored, or pass
`--dir <skills-dir>` — see [Sandboxed and custom locations](./docs/guide/agent-skills.md#sandboxed-and-custom-locations).

Then just ask, in any session:

> *"Trace how a request flows from the HTTP router to the database. Create a
> collection called `request-lifecycle` and bookmark each key hop: the route
> handler, the auth middleware, the service layer, and the query builder. Add a
> short note to each explaining its role."*

Later, in a fresh session and even after the code has moved around, you or another
agent can pick the context back up:

> *"Load the `request-lifecycle` collection and walk me through it."*

The bookmarks are structural, so they still resolve once the underlying code has
changed. Works with **Claude Code**, **GitHub Copilot**, **Gemini CLI**, and any
agent that loads `.agents/skills`.

### What you can ask for

Once a flow lives in a collection, anyone can reuse it: you, a teammate, or the
next agent session:

- 🧭 **Onboard a new engineer**
  > *"Load the `request-lifecycle` collection and give me a guided tour of how
  > this service handles a request, in the order the code runs."*
- 🔎 **Explain a code flow**
  > *"Bookmark the steps of the checkout flow into a `checkout` collection, then
  > summarize what each step is responsible for."*
- 🐞 **Hunt a bug in a known flow**
  > *"There's a bug where expired tokens are still accepted. Read the `auth-flow`
  > collection and tell me which hop is most likely responsible."*
- 💬 **Review code with comments**
  > *"Read the `request-lifecycle` collection and leave a comment on any line
  > that looks risky, anchored to the code it's about."*
- 🔗 **Relate two flows**
  > *"Compare the `request-lifecycle` and `background-jobs` collections. Where do
  > they share code or state, and where could they conflict?"*

📘 Walkthrough: [**Agent Workflow Guide**](./dev-docs/guides/agent-workflow-walkthrough.md) · [**Agent Skill source**](./extras/skills/codemark/SKILL.md)

### Ask your running agents about the code (experimental)

Comment threads double as a conversation with the agents working in your repo.
Mention one in a comment (`@claude is this safe?`) or press `a` on a thread in
the dashboard to pick a running session, and the comment is sent straight into
that agent's session. The agent reads the code and answers in the thread, and
the dashboard shows the answer as it lands. Several agents can join the same
thread: a mention goes to the agents it names, and a plain reply goes to the
agent that owns the thread. Typing `@` lists the agents a mention can reach.

| Agent | Setup | How comments reach it |
|---|---|---|
| Claude Code (v2.1.224+) | none: running sessions in the repo are found automatically | pushed into the session's cross-session inbox |
| pi | `codemark agent setup pi` | pushed through codemark's pi extension |
| opencode | `codemark agent setup opencode` | pushed through codemark's opencode plugin |
| Codex | `codemark agent setup codex` | the agent fetches them on its next turn (MCP) |
| Gemini CLI | `codemark agent setup gemini` | the agent fetches them on its next turn (MCP) |

`codemark agent sessions` lists the sessions a comment can go to, and
`codemark agent send <comment> --to <name>` sends one from the CLI.

📘 Guide: [**Live Agent Threads**](./docs/guide/live-agent-threads.md)

---

## 🖥️ Native Dashboard (TUI)

Codemark comes with a keyboard-driven dashboard in the style of `lazygit`. It's
the main way to browse and manage bookmarks, collections, and tours by hand.

```bash
codemark tui
```

> **Requires a [Nerd Font](https://www.nerdfonts.com/).** The dashboard uses glyph
> icons throughout, so set your terminal to a Nerd Font (e.g. `JetBrainsMono Nerd
> Font`) so they render correctly instead of showing as `□` placeholders.

![Browsing bookmarks in the TUI](./screenshots/images/codemark_tui_demo.gif)

#### 🎬 More demos

<table>
  <tr>
    <td align="center" width="240">
      <a href="./dev-docs/guides/demo-gallery.md#comments--agents-and-people">
        <img src="./screenshots/images/codemark_tui_comments_thumb.png" width="220" alt="Anchored code comments demo">
        <br><sub><b>Code comments</b></sub>
      </a>
    </td>
    <td align="center" width="240">
      <a href="./dev-docs/guides/demo-gallery.md#settings">
        <img src="./screenshots/images/codemark_tui_settings_thumb.png" width="220" alt="Settings overlay demo">
        <br><sub><b>Settings overlay</b></sub>
      </a>
    </td>
    <td align="center" width="240">
      <a href="./dev-docs/guides/demo-gallery.md#search--full-text--semantic">
        <img src="./screenshots/images/codemark_tui_search_thumb.png" width="220" alt="Full-text & semantic search demo">
        <br><sub><b>FTS &amp; semantic search</b></sub>
      </a>
    </td>
    <td align="center" width="240">
      <a href="./dev-docs/guides/demo-gallery.md#filtering-pane-contents">
        <img src="./screenshots/images/codemark_tui_filter_thumb.png" width="220" alt="Pane filtering demo">
        <br><sub><b>Filter pane contents</b></sub>
      </a>
    </td>
    <td align="center" width="240">
      <a href="./dev-docs/guides/demo-gallery.md#resizing--cycling-layouts">
        <img src="./screenshots/images/codemark_tui_layout_thumb.png" width="220" alt="Layout resizing demo">
        <br><sub><b>Resize &amp; cycle layouts</b></sub>
      </a>
    </td>
  </tr>
  <tr>
    <td align="center" width="240">
      <a href="./dev-docs/guides/demo-gallery.md#comments-beside-the-code">
        <img src="./screenshots/images/codemark_tui_side_comments_thumb.png" width="220" alt="Comment threads beside the code demo">
        <br><sub><b>Comments beside the code</b></sub>
      </a>
    </td>
    <td align="center" width="240">
      <a href="./dev-docs/guides/demo-gallery.md#single-column-layout">
        <img src="./screenshots/images/codemark_tui_single_column_thumb.png" width="220" alt="Single-column layout demo">
        <br><sub><b>Single-column layout</b></sub>
      </a>
    </td>
    <td align="center" width="240">
      <a href="./dev-docs/guides/demo-gallery.md#moving-a-collection-to-another-branch">
        <img src="./screenshots/images/codemark_tui_move_collection_thumb.png" width="220" alt="Move a collection to another branch demo">
        <br><sub><b>Move to another branch</b></sub>
      </a>
    </td>
    <td align="center" width="240">
      <a href="./dev-docs/guides/demo-gallery.md#find-in-the-preview">
        <img src="./screenshots/images/codemark_tui_preview_find_thumb.png" width="220" alt="Find in the preview demo">
        <br><sub><b>Find in the preview</b></sub>
      </a>
    </td>
    <td align="center" width="240">
      <a href="./dev-docs/guides/demo-gallery.md#bookmark-a-file-from-the-finder">
        <img src="./screenshots/images/codemark_tui_file_finder_thumb.png" width="220" alt="File finder demo">
        <br><sub><b>Bookmark from the finder</b></sub>
      </a>
    </td>
  </tr>
</table>

See the [**Demo Gallery**](./dev-docs/guides/demo-gallery.md) for the full-size animated walkthroughs.

### Themes

The TUI ships with built-in color schemes that re-theme the whole interface. Set
one in your config (`tui.theme`) or via the `CODEMARK_TUI_THEME` environment
variable; run `codemark-tui --list-schemes` to see what's available.

| Catppuccin Mocha | Everforest Dark |
| --- | --- |
| ![Catppuccin Mocha theme](./screenshots/images/codemark_tui_theme_catppuccin-mocha.png) | ![Everforest Dark theme](./screenshots/images/codemark_tui_theme_everforest-dark.png) |

### Dashboard features

- **⌨️ Keyboard-driven, vim-style navigation** A `lazygit`-like, fully
  keyboard-first interface. Move with `j`/`k` (or arrows), cycle panes with
  `Tab`, switch tabs with `[` / `]`, and resize panes with `+` / `-`. Press `?`
  at any time for a context-aware help overlay.
- **💬 Comments anchored to code** Comment on the exact lines a bookmark
  covers, not just the bookmark as a whole. In the code preview, `c` comments on
  the line under the cursor (`v` selects a range first), `r` replies, `E` edits
  your comment, and `d` deletes a thread; `n`/`N` jump between comments. Threads
  show inline under their code, or beside it in the side-by-side layout (`+` on
  the preview). Agents comment too, from the CLI
  (`codemark comment add <bookmark> --range 24-25 --created-by claude --body "..."`),
  and their comments land in the same threads. Each comment is anchored with its
  own structural query, so it follows its code as the file changes. Comment
  bodies render as markdown.
- **🤖 Comments to running agents** `a` on a thread sends it to a running
  agent session (Claude Code, pi, opencode, ...), picked from a list, and the
  agent's answer appears in the thread. Typing `@` in a comment completes the
  names of the agents a mention can reach. See
  [Ask your running agents](#ask-your-running-agents-about-the-code-experimental).
- **🗂️ Comments beside the code** The side-by-side layout puts threads in a
  rail to the right of the code, each lined up with the lines it points at. The
  code stays in one piece, and code and rail scroll together. Press `+` on the
  preview to switch to it and `-` to go back to inline threads.
- **📱 Single-column layout for narrow splits** In a narrow, tall terminal
  (fewer than 100 columns, at least 24 rows), the dashboard stacks the lists
  above the preview and folds the sections you're not using to a one-line title
  bar. Force it either way with `[tui].layout = "portrait"` or `"landscape"`.
- **🌿 Move or copy a collection to another branch** On the Collections tab,
  `m` moves the selected collection to another branch and `c` copies it. Both
  open a filterable branch picker. Codemark checks the collection against the
  branch's latest commit, then shows how many steps match before it writes
  anything. CLI: `codemark tour move` / `codemark tour copy`.
- **🌳 Worktree aware** A collection whose branch is checked out in another
  linked worktree is read from that worktree's files, so its health and previews
  match the code on that branch. These collections are marked with lazygit's
  worktree icon. See [Repository Registry & Worktrees](./docs/guide/repository-registry.md#git-worktrees).
- **⚡ Live refresh** When the CLI or an agent writes to the database, the
  dashboard rebuilds its lists within about a second, so you don't need to
  reload.
- **🖱️ Mouse & clipboard** Click to focus and select, and scroll to move
  around. A horizontal swipe scrolls the code preview sideways. Drag across text
  to select it, and it's copied when you release the button. Copying uses the
  system clipboard, with an OSC 52 fallback that works over SSH and in tmux.
- **🔄 Push / pull syncing** Publish collections and tours to a remote
  [codetours](./crates/codetours-server) server with `P` (push), and pull shared
  tours back down with `p`. Share curated walkthroughs across a team.
- **🔍 Semantic & full-text search** Press `/` to search, then toggle between
  **FTS** (SQLite full-text) and **Semantic** (local vector embeddings) modes.
  FTS finds exact terms; Semantic finds bookmarks by meaning, with no API key
  required.
- **📝 Customizable markdown previews** The details and collection-overview
  panes render through [Handlebars templates](./dev-docs/templates.md). Drop your
  own `details_panel.md` or `codemark_collection_overview.md` into the config
  directory to reshape what's shown.
- **🎨 Colorschemes & themes** Set `[tui].theme` in your config. Bundled
  options include `OneHalfDark` (default), `Dracula`, `Nord`, `gruvbox-dark`,
  `Solarized`, `Catppuccin Mocha`, and more. Base16/base24 schemes theme both the
  code preview *and* the surrounding UI chrome; drop your own `.tmTheme` or
  base16 `.yaml` files into the `themes/` config subdirectory to add custom ones.
  See [Configuration](./dev-docs/configuration.md).
- **✏️ Open in any editor** Press `o` on a bookmark to jump straight to the
  code in your configured editor (terminal or GUI). Configure per–file-extension
  commands via the `[open]` config section; see
  [Configuration](./dev-docs/configuration.md).

---

## 🛠️ Features

- 🧠 **Smart Resolution**: Queries are anchored to named structures and survive refactoring and reformatting via tiered matching (Exact → Relaxed → Hash Fallback).
- 🖥️ **Interactive Dashboard**: Lazygit-style TUI for efficient, keyboard-first interaction.
- 📑 **Rich Metadata**: Captures AST structure, git context, content hashes, and append-only notes/tags.
- 🔍 **Semantic Search**: Find code by intent (e.g., *"where is authentication handled?"*) with local embeddings, no API key.
- 💬 **Anchored Comments**: Comment threads pinned to lines inside a bookmark, from you or your agent, that follow the code as it moves.
- 🤖 **Live Agent Threads**: Send a comment to a running Claude Code, pi or opencode session (or let Codex and Gemini fetch it) and get the answer back in the thread.
- 🗃️ **Collections**: Group bookmarks into logical sets for specific tasks.
- 📦 **Git Integrated**: Track bookmarks across commits and branches.
- 🧩 **Agent Skills**: An installable skill that teaches AI coding agents to bookmark for you. Works with Claude Code, GitHub Copilot, Gemini CLI, and any agent that loads `.agents/skills`.
- 🌍 **Any Language**: grammars load at runtime from WASM, so the binary stays small. `codemark languages install rust` fetches a verified grammar and a curated profile in one step.

---

## 💻 Installation

Prebuilt binaries are published for **macOS** (Apple Silicon & Intel), **Linux** (x86_64, glibc), and **Windows** (x86_64). Choose whichever method you prefer.

### Homebrew (macOS / Linux)
```bash
brew install DanielCardonaRojas/codemark/codemark
```

### Install script (macOS / Linux)
```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/DanielCardonaRojas/codemark/releases/latest/download/codemark-cli-installer.sh | sh
```
Installs `codemark` to `$XDG_BIN_HOME`, else `$XDG_DATA_HOME/../bin`, else `~/.local/bin`, and adds that directory to your `PATH` if it isn't already there. Want it in `~/.cargo/bin`? Use the [Cargo](#cargo-build-from-source) method instead.

> Upgrading from 0.10.x or earlier (which installed to `~/.cargo/bin`)? Remove the old binary so it doesn't shadow the new one: `rm ~/.cargo/bin/codemark` (macOS/Linux) or `Remove-Item ~/.cargo/bin/codemark.exe` (Windows).

### PowerShell (Windows)
```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/DanielCardonaRojas/codemark/releases/latest/download/codemark-cli-installer.ps1 | iex"
```

### mise
```bash
mise use -g github:DanielCardonaRojas/codemark
```

### Cargo (build from source)
```bash
cargo install --git https://github.com/DanielCardonaRojas/codemark codemark-cli
```
*Requires Rust 1.85+ (edition 2024). SQLite is bundled.*

> The script, PowerShell, and `mise` methods install prebuilt binaries from the [GitHub releases](https://github.com/DanielCardonaRojas/codemark/releases). You can also download a platform archive there directly.

### Terminal UI
`codemark tui` opens the interactive dashboard. The prebuilt `codemark` binary (script, PowerShell, mise) and Homebrew all bundle the dashboard, so it works out of the box with no extra install.

Jump straight to a collection, a layout, or both: `codemark tui --collection login-flow --layout code` (see `codemark tui --help` for every layout).

If you build a lean CLI from source with `--no-default-features` (dropping the bundled TUI), `codemark tui` instead looks for a standalone `codemark-tui` on your `PATH`; add it with:
```bash
cargo install --git https://github.com/DanielCardonaRojas/codemark codemark-tui
```

---

## 🚦 Quick Start

> **Repo-aware by default.** Codemark automatically detects the current Git
> repository (walking up from your working directory) and stores bookmarks
> alongside it, with no setup required. You can also operate on a repo from any path
> by referencing it by identity with `--repo <owner/name>`, or point at a
> specific database with `--db <path>` / the `CODEMARK_DB` env var.

Prefer to drive it yourself instead of through an agent? The CLI is all you need.

### 1. Bookmark a range
```bash
codemark add --file src/auth.rs --range 42-67 --tag auth --note "token validation entrypoint"
```

### 2. Find it again, even after the code moves
```bash
codemark list                 # see everything you've marked
codemark resolve <id>         # re-locate a single bookmark
codemark search "auth"        # full-text + semantic search
```

### 3. Browse with the dashboard
```bash
codemark tui
```

See the [**Full Command Reference**](./dev-docs/CLI.md) for every subcommand and flag, including collections, tours, snippet matching, and multi-repo queries.

---

## 🌐 Supported Languages

Codemark is powered by Tree-sitter. Since 0.8.0 grammars are **not compiled
into the binary** — each language loads at runtime as a WASM grammar from the
[grammar registry](#from-the-grammar-registry-one-command), which roughly halved
the binary size. Install what you use, once:

```bash
codemark languages install rust      # likewise swift, typescript, python, go, java, c_sharp, …
```

A command that meets a language with no grammar installed says which one to
install; the agent skill installs it for you. **Dart** is the one language still
built in, until the registry has a prebuilt grammar for it.

> **Upgrading from 0.7?** Rust, Swift, TypeScript, Python, Go, Java and C# used
> to be built in. Existing bookmarks keep working once the grammar is installed
> — including C# bookmarks stored as `csharp`. `.tsx` files now have their own
> `tsx` grammar (`codemark languages install tsx`), which parses JSX. Bookmarks
> on `.tsx` files made before 0.8.0 recorded `typescript`, so they also need
> `codemark languages install typescript`.

### From the grammar registry (one command)

Any other language loads at runtime from a WASM grammar — no recompile. The
quickest route is the [**grammar profile registry**](https://github.com/DanielCardonaRojas/codemark-grammars),
which installs the grammar *and* a curated profile in one step:

```bash
codemark languages registry list     # what's available
codemark languages install ruby      # downloads, verifies, installs
```

Available today:

| Language | Extensions | |
|---|---|---|
| **Bash** | `sh`, `bash` |  |
| **C#** (`c_sharp`) | `cs`, `csx` |  |
| **Go** | `go` |  |
| **Java** | `java` |  |
| **JavaScript** | `js`, `jsx`, `mjs`, `cjs` |  |
| **Lua** | `lua` |  |
| **PHP** | `php`, `phtml` |  |
| **Python** | `py`, `pyi`, `pyw` |  |
| **Ruby** | `rb`, `rake`, `gemspec` |  |
| **Rust** | `rs` |  |
| **Scala** | `scala`, `sc` |  |
| **Swift** | `swift` |  |
| **TSX** | `tsx` |  |
| **TypeScript** | `ts` |  |
| **Zig** | `zig`, `zon` |  |

The registry hosts **profiles, not binaries** — each entry points at the
prebuilt `.wasm` published by the grammar's own project, pinned by SHA-256.
Codemark verifies the digest before installing and refuses anything else.
Point `registry_url` at a fork or a `file://` path for air-gapped use.

Each entry carries a **profile** — the per-language metadata that tells the
query generator which node kinds anchor a bookmark and which ones belong in a
breadcrumb. See [Profiles and Queries](https://danielcardonarojas.github.io/codemark/docs/guide/profiles-and-queries)
for how that works, or
[MANIFEST.md](https://github.com/DanielCardonaRojas/codemark-grammars/blob/main/MANIFEST.md)
for the field reference. Contributions welcome — the registry verifies every
profile against committed breadcrumb snapshots in CI.

### Bring your own grammar

For a language the registry doesn't cover, supply the `.wasm` yourself:

```bash
codemark languages add ./tree-sitter-elm.wasm --name elm --extensions elm
codemark languages validate          # checks the profile against the grammar
```

The accompanying `manifest.json` carries the **profile** — the node kinds that
anchor queries, a cross-language label vocabulary, and the ancestors that make
breadcrumbs. It's what turns "parses" into "useful", and a wrong entry fails
silently rather than erroring, so `validate` after any edit.

Rather than hand-writing one, a build with `--features profile-authoring` can
generate it from a real parse and show its reasoning:

```bash
codemark languages profile init ./tree-sitter-elm.wasm --sample Main.elm
```

See the
[**Dynamic Grammars guide**](https://danielcardonarojas.github.io/codemark/docs/guide/dynamic-grammars)
for the loading architecture, and
[`dev-docs/guides/manifest-anatomy.md`](dev-docs/guides/manifest-anatomy.md)
for what every manifest field means and how each one fails.

Profiles you build are worth [contributing back](https://github.com/DanielCardonaRojas/codemark-grammars/blob/main/CONTRIBUTING.md).

## 🎨 Customizing Markdown Output

Codemark formats command output and TUI previews with [Handlebars](https://handlebarsjs.com/) templates. Override the default for `codemark show` (and the TUI panes) by dropping your own template in the config directory:

```bash
mkdir -p ~/.config/codemark/templates
cp ./templates/codemark_show.md ~/.config/codemark/templates/
$EDITOR ~/.config/codemark/templates/codemark_show.md
```

For the full template specification, covering every available variable, loops,
conditionals, helpers, and the default templates, see the
**[Templates reference](./dev-docs/templates.md)**.

---

## 📖 Documentation

- [**Full Command Reference**](./dev-docs/CLI.md): Detailed flag and subcommand guide.
- [**Configuration**](./dev-docs/configuration.md): Editor setup, themes, global/local config, and semantic search.
- [**Templates**](./dev-docs/templates.md): Customize markdown output and TUI previews.
- [**Agent Workflow Guide**](./dev-docs/guides/agent-workflow-walkthrough.md): End-to-end walkthrough of using Codemark with an AI agent.
- [**Agent Skill**](./extras/skills/codemark/SKILL.md): The skill installed by `codemark install-skill` (Claude Code, Copilot, Gemini, and more).

---

## 🏗️ Built With

Codemark is a **local-first** Rust workspace. No cloud service, account, or API
key is required for any core feature.

| Layer | Technology |
|-------|------------|
| **Language** | [Rust](https://www.rust-lang.org) (workspace: `codemark-core`, `codemark-cli`, `codemark-tui`, `codetours-server`) |
| **Structural parsing** | [tree-sitter](https://tree-sitter.github.io/tree-sitter/) |
| **Storage** | [SQLite](https://www.sqlite.org) via `rusqlite` (bundled), with [`sqlite-vec`](https://github.com/asg017/sqlite-vec) for vector search and FTS5 for full-text search |
| **Embeddings** | Local models run on [`candle`](https://github.com/huggingface/candle) for semantic search with no API key |
| **TUI** | [`ratatui`](https://ratatui.rs) + `crossterm`, with [`syntect`](https://github.com/trishume/syntect) syntax highlighting |
| **Markdown** | [`pulldown-cmark`](https://github.com/pulldown-cmark/pulldown-cmark) renders the details and collection-overview previews |
| **Templating** | [Handlebars](https://handlebarsjs.com/) |
| **Sync server** | [`axum`](https://github.com/tokio-rs/axum) + `tokio`, JWT auth (the `codetours` server) |
| **Git integration** | [`git2`](https://github.com/rust-lang/git2-rs) (libgit2) |

---

## 🛡️ License

Released under the [MIT License](LICENSE).
