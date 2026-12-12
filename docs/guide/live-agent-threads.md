# Live Agent Threads

::: warning Experimental
Live agent threads are new and may change. They work today with Claude Code,
pi and opencode (pushed), and with Codex, Gemini CLI or any MCP client (pulled).
:::

A comment thread in codemark can be a conversation with the agents working in
your repo. You write a comment on the code, send it to a running agent session,
and the agent answers in the same thread. The dashboard shows the answer as soon
as it lands, and several agents can take part in one thread.

```mermaid
sequenceDiagram
  participant You as You (TUI / CLI)
  participant DB as Repo database
  participant Agent as Agent session
  You->>DB: comment with @pi (or `a` on a thread)
  DB->>Agent: comment pushed into the session
  Agent->>Agent: reads the code
  Agent->>DB: codemark comment reply ...
  DB-->>You: answer appears in the thread
```

## Set up your agents

Each agent needs codemark to know it is running. How that happens depends on
the agent:

| Agent | Setup | How comments reach it |
|---|---|---|
| **Claude Code** (v2.1.224+) | None | Pushed into the session's [cross-session inbox](https://code.claude.com/docs/en/cross-session-messaging) |
| **pi** | `codemark agent setup pi` | Pushed through codemark's pi extension |
| **opencode** | `codemark agent setup opencode` | Pushed through codemark's opencode plugin |
| **Codex** | `codemark agent setup codex` | Pulled: the agent fetches them on its next turn |
| **Gemini CLI** | `codemark agent setup gemini` | Pulled: the agent fetches them on its next turn |
| **Any other MCP client** | Run `codemark agent mcp <name>` as a stdio MCP server | Pulled |

*Pushed* means the comment shows up in the agent's session on its own, the
moment you send it. *Pulled* means it waits until the agent calls the
`codemark_inbox` tool, which it does on its next turn or when you ask it to
check codemark.

The [agent skill](./agent-skills.md) is optional for live threads: every
comment an agent receives spells out the command that answers it. The skill
helps agents start threads of their own and know the mention rules.

### Claude Code

Nothing to install. Start `claude` in the repo (or any worktree of it). Every
Claude Code session from v2.1.224 binds an inbox socket, and codemark finds the
repo's running sessions in `~/.claude/sessions/`. A session is listed under its
name, so name it with `/rename` to mention it easily.

```sh
codemark agent sessions
# 26c6cddb-…  claude-code  agent-messaging  live  inbox, busy
```

A session running in bypass-permissions mode asks you to accept each incoming
message. Claude Code's `crossSessionInbound` setting controls whether messages
from other processes are accepted.

### pi

```sh
codemark agent setup pi       # writes ~/.pi/agent/extensions/codemark/
pi --model <provider/model>
```

The extension is installed for every repo. When pi starts in a repo with a
codemark database, the extension opens a socket and registers itself as `pi`.
The first time, pi asks you to trust the folder.

### opencode

```sh
codemark agent setup opencode            # this repo: .opencode/plugins/codemark.ts
codemark agent setup opencode --global   # every repo: ~/.config/opencode/plugins/
opencode
```

The plugin registers as `opencode` when opencode starts. Comments go into the
chat you last sent a message in, so send one message first. Without one, the
plugin picks the most recently updated session for that folder.

`.opencode/` in the repo is local setup: add it to `.gitignore`, or install
with `--global`. If an earlier codemark wrote an `mcp.codemark` entry to
`opencode.json`, remove it, or opencode registers twice.

### Codex and Gemini CLI

```sh
codemark agent setup codex    # adds [mcp_servers.codemark] to ~/.codex/config.toml
codemark agent setup gemini   # writes .gemini/settings.json in the repo
```

Each agent starts the codemark MCP server, which registers a session. Comments
wait in the database until the agent calls `codemark_inbox`; meanwhile the
thread shows *waiting for codex's next turn*.

### After upgrading codemark

The pi extension and the opencode plugin are embedded in the codemark binary.
Run `codemark agent setup pi` / `opencode` again after an upgrade so the
installed copy matches, with the same scope: `codemark agent setup opencode
--global` if you installed it for every repo. If the agent's `codemark` on `PATH` is a different
build from the one you set it up with, set `CODEMARK_BIN` for the agent.

## Send a comment to an agent

### From the dashboard

1. In the code preview, `c` comments on the code under the cursor (`v`
   selects a range first) and `r` replies to the thread under the cursor.
2. Type `@` to address an agent. A list shows every agent a mention can
   reach, with its kind and (for Claude Code) whether it is idle or busy:

   ```
   @agent-messaging       claude-code · busy
   @tagging-improvements  claude-code · idle
   @pi                    pi
   @opencode              opencode
   ```

   Keep typing to narrow it, `↑`/`↓` to choose, `Tab` or `Enter` to insert the
   name, `Esc` to close the list. `Ctrl+S` saves the comment.
3. Or press `a` on an existing thread and pick a session from the list.

The thread then shows where the comment is: *sending to pi…*, *pi is
answering…*, *waiting for codex's next turn*, or *delivery failed: …*. The
answer replaces the status when it lands.

### From the CLI

```sh
# A new thread for pi
codemark comment add <bookmark-id> --range 42-50 --body "@pi is this safe?"

# A reply in a thread: goes to the thread's agent, or to the ones it mentions
codemark comment reply <comment-id> --body "What would you change?"

# Send an existing comment to a session by name
codemark agent send <comment-id> --to opencode

# The sessions a comment can go to
codemark agent sessions
```

`comment add` and `comment reply` print on stderr where the comment went
(*codemark: sent to pi*), or why it went nowhere.

## What the agent sees and how it answers

A pushed comment arrives as a message from `codemark` with the comment, the
thread so far, the file and lines, and the exact command to answer:

```text
Daniel mentioned you in a codemark thread on `src/lib.rs` (L2-L4: s.parse()…):

@pi is this safe?

This is a code-review comment from codemark, sent to this session by the user.
Read the code at that location if you need to, then answer in the thread with:

codemark --db /repo/.codemark/codemark.db comment reply 9ecd05a4-… \
  --session c9b7ca5a-… --delivery 90780eff-… --created-by pi --body "<your answer>"
```

The command names the database by absolute path, so it lands in the right repo
even when the agent works in another worktree. Agents with the MCP server
answer with the `codemark_reply` tool instead.

## Who gets a comment

| You write | It goes to |
|---|---|
| A new comment with `@opencode` | opencode, which now owns the thread |
| A reply with no mention | The agent that owns the thread |
| A reply with `@agent-messaging` in opencode's thread | Only that Claude Code session, once. opencode keeps the thread |
| `@claude` while two Claude Code sessions run | Nobody. You are told the names to pick from |

An `@name` is a session's own name (`@agent-messaging`) or an agent kind
(`@claude`, `@pi`, `@opencode`, `@codex`). A kind reaches a session only when
exactly one running session has it; with several, mention one by name or press
`a`. Mentions inside backtick code are ignored.

If pi or opencode restarts, its new session takes over the threads the old one
owned. A resumed Claude Code session keeps its own.

## Troubleshooting

| Symptom | Likely cause | What to do |
|---|---|---|
| The agent isn't in the `@` list or the `a` picker | It never registered: no extension, or it started before setup | Run `codemark agent sessions`; re-run `agent setup` and restart the agent |
| An agent started while a draft is open isn't in the `@` list | The list is read once per draft | Open a new draft |
| pi or opencode starts but never registers | Its `codemark` on `PATH` is an older build without `agent register --address` | Upgrade codemark, or set `CODEMARK_BIN` |
| The toast says *@claude matches …* | Several sessions answer to that name | Mention one by name, or press `a` |
| *no running agent answers to @name* | No running session has that name or kind | Check `codemark agent sessions` |
| *waiting for codex's next turn* for a long time | Pulled agents only look when they take a turn | Ask the agent to check its codemark inbox |
| *delivery failed* | The session's socket is gone (the agent exited) | Start the agent again and resend with `a` |

For the logs, run the TUI with `RUST_LOG=codemark::agent=debug` and read
`$TMPDIR/codemark-tui.log.<date>`.

## How it works

- **Sessions.** Each running agent is a row in the repo database
  (`agent_sessions`) with a kind, a name and, for pushed agents, an address:
  the Unix socket comments are written to. Claude Code sessions are mirrored
  from Claude Code's own session registry; pi and opencode register theirs with
  `codemark agent register --address <socket> --pid <pid>`; MCP agents register
  when their server starts.
- **Deliveries.** Sending a comment queues a delivery for each session it is
  for. A dispatcher in the TUI and CLI writes queued deliveries to their
  session's socket as one JSON line, the frame Claude Code's inbox takes:
  `{"type":"user","message":{"role":"user","content":"…"}}`. Pulled agents
  claim theirs through `codemark_inbox`. A delivery is *queued*, then
  *delivered*, then *answered* when the agent replies with its delivery id.
- **Liveness.** A pushed session is live while its socket exists and its
  process runs; codemark ends the others (and removes a dead extension's
  socket). An MCP session is live while its server keeps its heartbeat.
- **Security.** Extension sockets live in `/tmp/codemark-<uid>/`, readable by
  your user only. Claude Code's inbox takes the per-session token from its own
  key file.

See [`extras/pi-extension`](https://github.com/DanielCardonaRojas/codemark/tree/main/extras/pi-extension)
and [`extras/opencode-plugin`](https://github.com/DanielCardonaRojas/codemark/tree/main/extras/opencode-plugin)
for the extension sources.
