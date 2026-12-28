# The Agent Skill

Codemark ships with an installable skill that teaches your coding agent to create
and recall structural bookmarks on its own. The context it builds in one session
is still there in the next — so you **stop struggling to find the code you and
your agent have already discovered**, and can **leave targeted comments** for the
next agent to pick up exactly where the last one left off.

Works with **Claude Code**, **GitHub Copilot**, **Gemini CLI**, and any agent
that loads `.agents/skills`.

## Install

```bash
codemark install-skill --agent claude --scope user
```

Use `--scope project` to install it into a single repo (committed in
`.agents/skills`), or `--scope user` for every project.

The skill is built into the `codemark` binary, so installing it needs no
network access and always matches the binary that wrote it.

### Keeping the skill in sync with the binary

Agents read the installed copy, not the binary, so upgrading codemark leaves
installed skills behind. Each install records the codemark version it was
written for (a `VERSION` file next to `SKILL.md`, mirrored in the
`metadata.codemark-version` frontmatter field). After upgrading, refresh every
stale install from the new binary:

```bash
codemark install-skill --update
```

To see what would change without touching anything, run the check instead:

```bash
codemark install-skill --check --format table
```

Every install whose version differs from the binary (`mismatch`), or that
predates version pinning and records no version (`unversioned`), is listed with
the command that updates it. Narrow either command with `--agent`/`--scope`.
Both cover your user-scope installs plus project installs from the current
directory up to its repository root. They don't look inside other projects, so
run them from each project that has its own skill install.

Skills also check themselves at the start of a session: the agent compares the
version the skill was written for with `codemark --version` and tells you to
run `--update` when they differ. That check needs no filesystem access, so it
works inside sandboxes too. Skills installed before version pinning don't
include it, so after upgrading run `codemark install-skill --update` once
yourself.

### Installing another release's skill

`--version <tag>` downloads the skill of a different codemark release from
GitHub instead of using the built-in one. Versions are compared exactly
(codemark doesn't follow semver), so such an install is **pinned**: `--check`
reports it as `pinned` rather than `mismatch`, `--update` leaves it alone, and
the skill tells the agent not to warn about the difference. Reinstall without
`--version` to go back to the built-in skill.

The pin is a `PINNED` marker file that this version of the CLI writes next to
`SKILL.md`, and it is only written when `<tag>` differs from the binary's
version (a `--version` equal to the binary's installs the built-in skill).

A `--version` install made by an older CLI has no marker, so `--update` treats
it as stale and replaces it. To keep such an install, re-pin it **after
upgrading codemark to a different version and before running `--update`**,
with the same target as the original install: `--dir`, or `--agent`/`--scope`
run from the directory you originally installed from (for a project install,
the same directory, not a subdirectory, or a second install is created):

```bash
codemark install-skill --agent claude --scope user --version <tag> --force
```

### Sandboxed and custom locations

When your agent runs in a sandbox (e.g.
[agent-sandbox.nix](https://github.com/archie-judd/agent-sandbox.nix)), its
config directory is often mounted somewhere other than `~/.claude`.

- **Claude Code** — user-scope installs, checks, and updates honor
  `CLAUDE_CONFIG_DIR`, exactly like Claude Code does, so the skill lands in
  `$CLAUDE_CONFIG_DIR/skills/codemark`:

  ```bash
  CLAUDE_CONFIG_DIR=/path/to/claude codemark install-skill --agent claude --scope user
  ```

- **Any other location** — pass the skills directory explicitly. The skill is
  installed into `<dir>/codemark`, and `--check`/`--update` accept the same
  directory:

  ```bash
  codemark install-skill --dir /path/to/skills
  codemark install-skill --update --dir /path/to/skills
  ```

`--dir` replaces `--agent`/`--scope`, and installs only the skill folder (no
Gemini command shim).

If a skill folder is a symlink (e.g. one agent's skill linked to another's to
share it), installs and `--update` write to the link's destination and keep
the link — even when the destination is outside the scope being updated, such
as a project install linked to a user-scope one.

### Read-only skill directories and Nix

When the skill directory is managed declaratively (home-manager, a Nix
derivation) or read-only inside the sandbox, have the binary write the files
for you at build time. `--dir` works offline, so it runs inside a Nix build:

```bash
codemark install-skill --dir "$out"   # writes $out/codemark/...
```

Or print a single file to stdout — `SKILL.md` by default, or any reference file
it links to:

```bash
codemark install-skill --print > SKILL.md
codemark install-skill --print queries/rust.md
```

::: tip Author identity
When the agent creates bookmarks it identifies itself with `--created-by`
(`claude`, `copilot`, `gemini`, `pi`). You can then filter by author —
`codemark list --author claude` — to see exactly what each agent contributed.
:::

## How the agent discovers bookmarks

Once the skill is installed, the agent searches intelligently rather than
re-reading files. In priority order:

| Strategy | When the agent uses it |
|----------|------------------------|
| **Semantic search** | Natural-language or conceptual queries — *"where is auth handled?"* |
| **Tag filtering** | Specific concepts or layers — `--tag feature:auth --health active` |
| **File-aware search** | Discussing a specific module — `--file src/auth.rs` |
| **Collection browsing** | Loading a whole flow — `codemark tour show <name> --format markdown` |
| **Hybrid** | Combine semantic search with filters — `search "middleware" --health active --collection auth-flow` |

## Creating bookmarks

The agent always targets by range first (most reliable), with snippet- and
query-based fallbacks for precision. The recommended pattern is to add bookmarks
**directly into a collection** with focused notes:

```bash
# Preferred: range-based, multiple focused notes, into a collection
codemark add --file src/auth.rs --range 42 \
  --note "Core auth entry point — all signed requests pass through here" \
  --note "Verifies JWT signature and expiry" \
  --collection login-flow --created-by claude

# Snippet-based (when only the code is known, not the range)
echo 'func validateToken' | codemark add --file src/auth.swift --snippet \
  --note "Validates JWT tokens" --collection login-flow

# Raw tree-sitter query (extreme precision / disambiguation)
codemark add --file src/auth.swift \
  --query '(function_declaration name: (simple_identifier) @name (#eq? @name "validateToken")) @target' \
  --note "Token validation function" --collection login-flow
```

## Notes vs. comments — two channels

Every bookmark has two distinct, durable-vs-ephemeral channels. Using them
correctly is what lets you **provide targeted comments for AI agents** without
polluting the durable explanations:

| Channel | Flag | Format | Lifetime | Use for |
|---------|------|--------|----------|---------|
| **Notes** | `--note` | plain prose | durable, reusable | *What the code is and why it matters* — context-independent. |
| **Comments** | `--comment` | **markdown** | task/session-scoped | Discussion tied to a task, ticket, or PR — links, lists, code blocks. |

```bash
# Durable note (reusable across any session) + targeted markdown comment
codemark add --file src/auth.rs --range 42 \
  --note "Validates the session cookie before any handler runs" \
  --comment "Touched for **ENG-42** (session fixation). See [PR #128](https://github.com/org/repo/pull/128); needs a regression test." \
  --created-by claude

# Add a follow-up comment later without disturbing the notes
codemark edit <id> --comment "Confirmed fixed by rotating the session id on login. Closing ENG-42."
```

Each `--note` creates a **separate** annotation entry, so multiple agents can
layer context over time — document behavior, performance, and security as
independent notes, and add more later without editing prior ones.

## Tag taxonomy

Structured, colon-prefixed tags power precise filtering. Apply multiple when
creating a bookmark (the `add`/`edit`/`annotate` commands all accept repeated
`--tag`):

| Prefix | Example | Meaning |
|--------|---------|---------|
| `feature:` / `domain:` | `feature:auth` | Feature or domain area |
| `layer:` | `layer:api` | Architectural layer (`api`/`business`/`data`/`infra`/`ui`/`config`) |
| `role:` | `role:entrypoint` | Responsibility (`entrypoint`/`handler`/`service`/`repository`/`middleware`/`validator`/`error`/…) |
| `type:` | `type:function` | Code-element kind (`function`/`class`/`interface`/`enum`/…) |
| `task:` / `pr:` / `issue:` | `task:fix-123` | Linked work item |
| `security:` | `security:auth` | Security-sensitive code |
| `module:` / `crate:` / `package:` | `crate:auth` | Module/package context (per-language) |

::: warning Filtering is single-tag
`list --tag` matches **one** tag at a time — combine it with `--health`,
`--author`, `--lang`, or `--collection`. To narrow by several concepts at once,
use semantic search instead (which has `--lang`/`--author`/`--health`/`--collection`
filters but no `--tag`).
:::

### Recommended combinations

```bash
# Auth entry point
--tag feature:auth --tag layer:api --tag role:entrypoint --tag security:auth

# Database query
--tag feature:users --tag layer:data --tag role:repository

# Configuration
--tag layer:config --tag role:constant
```

## Example prompts

### Remember a flow
> *"Trace how a request flows from the HTTP router to the database. Create a
> collection called `request-lifecycle` and bookmark each key hop. Add a note to
> each explaining its role."*

### Recall it later
> *"Load the `request-lifecycle` collection and walk me through it."*

### Onboard
> *"Load the `request-lifecycle` collection and give me a guided tour of how this
> service handles a request, in the order the code runs."*

### Hunt a bug with targeted context
> *"There's a bug where expired tokens are still accepted. Read the `auth-flow`
> collection and tell me which hop is most likely responsible. Bookmark anything
> suspicious with a comment for the next session."*

### Relate two flows
> *"Compare the `request-lifecycle` and `background-jobs` collections. Where do
> they share code or state, and where could they conflict?"*

## Session lifecycle

```mermaid
flowchart LR
  S["Session start\nload active bookmarks"] --> W["Work\nbookmark critical code\nwith notes"]
  W --> C["Leave comments\nfor tasks/tickets"]
  C --> E["Session end\nvalidate health"]
  E -. next session .-> S
```

- **Start**: `codemark list --health active` to restore context.
- **During**: bookmark entry points, boundaries, error paths — what you'd want to
  know if starting over tomorrow.
- **End**: `codemark health check --auto-archive` so the next session starts with
  accurate references.
