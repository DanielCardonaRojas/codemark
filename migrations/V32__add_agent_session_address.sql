-- V32__add_agent_session_address.sql
--
-- Where a session can be messaged directly. For Claude Code this is the
-- session's cross-session inbox socket (`/tmp/cc-socks/<pid>.sock`), read from
-- `~/.claude/sessions/<pid>.json` or from the channel adapter's
-- CLAUDE_CODE_MESSAGING_SOCKET. A session with an address gets its replies
-- written to that socket by whichever codemark process dispatches them (the
-- TUI, `codemark comment add/reply`, `codemark agent dispatch`), so it needs
-- no channel and no Monitor-run watcher.
--
-- Unreleased: fold into V29 before the bridge ships.
ALTER TABLE agent_sessions ADD COLUMN address TEXT;
CREATE INDEX IF NOT EXISTS idx_agent_sessions_external_ref ON agent_sessions(external_ref);
