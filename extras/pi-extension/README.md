# Codemark bridge for pi (experimental)

Comments sent to pi from codemark (an `@pi` mention, a reply on a thread pi
owns, or `codemark agent send --to pi`) are pushed into the running pi
session, and pi's answers appear in the codemark TUI live.

```sh
codemark agent setup pi
```

This writes the extension to `~/.pi/agent/extensions/codemark/`, matching
your codemark version (re-run it after upgrading codemark). Then start `pi`
in a repo with a codemark database.

On session start the extension listens on a Unix socket under
`/tmp/codemark-<uid>/` and registers it with
`codemark agent register --kind pi --address <socket> --pid <pid>`. Codemark
writes each comment to that socket as one JSON line, the same frame a Claude
Code session's inbox takes:

```json
{"type":"user","message":{"role":"user","content":"<the comment and how to answer>"}}
```

The extension hands the content to pi as a follow-up message. pi answers with
the `codemark comment reply` command the message spells out, or the
`codemark_reply` tool. The session ends when pi exits and the socket goes.

Set `CODEMARK_BIN` if `codemark` is not on `PATH`.
