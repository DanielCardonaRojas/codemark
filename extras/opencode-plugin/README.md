# Codemark bridge for opencode (experimental)

Comments sent to opencode from codemark (an `@opencode` mention, a reply on a
thread opencode owns, or `codemark agent send --to opencode`) are pushed into
the running opencode session, and its answers appear in the codemark TUI live.

```sh
codemark agent setup opencode            # this repo: .opencode/plugins/codemark.ts
codemark agent setup opencode --global   # every repo: ~/.config/opencode/plugins/
```

The plugin listens on a Unix socket under `/tmp/codemark-<uid>/` and
registers it with `codemark agent register --kind opencode --address <socket> --pid <pid>`.
Codemark writes each comment to it as one JSON line (the frame a Claude Code
session's inbox takes), and the plugin prompts it into the session in use:
the last one you sent a message in, else the most recently updated one.
opencode answers with the `codemark comment reply` command the message spells
out.

Set `CODEMARK_BIN` if `codemark` is not on `PATH`. Tested with opencode
1.19.6.
