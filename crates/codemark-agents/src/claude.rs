//! The Claude Code channel: a stdio MCP server Claude Code spawns.
//!
//! It declares the `claude/channel` capability, registers an agent session,
//! and pushes each reply to a thread this session owns as a
//! `notifications/claude/channel` event. The tools and instructions are the
//! shared [`AgentServer`]'s; Claude answers with `codemark_reply`. See
//! <https://code.claude.com/docs/en/channels-reference>.
//!
//! Channels are a research preview: Claude Code must be started with
//! `--dangerously-load-development-channels server:codemark` (or `--channels`
//! once allowlisted). Without it Claude Code still spawns this server as a
//! plain MCP server and drops the events, so `codemark_inbox` offers the same
//! replies on demand.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use codemark_core::engine::agent::AgentSession;
use codemark_core::storage::db::Database;

use crate::claude_inbox::{self, ReplyVia, absolute};
use crate::mcp::{self, Outbound};
use crate::runtime::{self, DeliveryEvent};
use crate::server::{AgentServer, Delivery};

/// Session kind recorded for Claude Code.
pub const KIND: &str = "claude-code";

/// The `notifications/claude/channel` params for `event`. `meta` keys must
/// be identifiers (letters, digits, `_`): others are dropped by Claude Code.
pub fn channel_params(event: &DeliveryEvent) -> Value {
    let content = runtime::describe_event(event);
    json!({
        "content": content,
        "meta": {
            "thread_id": event.thread_id,
            "delivery_id": event.delivery_id,
            "bookmark_id": event.bookmark.id,
            "file": event.bookmark.file,
            "author": event.author,
        }
    })
}

/// The Claude Code session this adapter runs under, from the environment
/// Claude Code gives its MCP servers: the session id (the registry's
/// `sessionId`) and, with cross-session messaging, its inbox socket and token.
#[derive(Debug, Clone, Default)]
pub struct ClaudeEnv {
    pub session_id: Option<String>,
    pub socket: Option<PathBuf>,
    pub token: Option<String>,
}

impl ClaudeEnv {
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Self {
            // CLAUDE_SESSION_ID was never set; Claude Code exports this one.
            session_id: var("CLAUDE_CODE_SESSION_ID").or_else(|| var("CLAUDE_SESSION_ID")),
            socket: var("CLAUDE_CODE_MESSAGING_SOCKET").map(PathBuf::from),
            token: var("CLAUDE_CODE_MESSAGING_TOKEN"),
        }
    }
}

/// Run the channel on stdio until Claude Code closes stdin.
///
/// With an inbox socket in the environment, replies are written to it (they
/// arrive as messages from `@codemark`, and as this process is the session's
/// own child they pass its inbound controls); otherwise they are pushed as
/// channel events, with the Monitor-run watcher as the fallback.
pub fn run(
    db_path: &Path,
    label: Option<String>,
    codemark_exe: Option<PathBuf>,
) -> codemark_core::error::Result<()> {
    let env = ClaudeEnv::from_env();
    let db = Database::open(db_path)?;
    // One row per Claude Code session: the TUI or CLI may already have
    // found this one in Claude Code's registry (and own threads through it).
    let mut fresh =
        AgentSession::new(KIND, Some(label.unwrap_or_else(|| "claude".into()))).with_push(true);
    fresh.external_ref = env.session_id.clone();
    let mut session = db.get_or_insert_agent_session_by_external_ref(&fresh)?;
    let socket = env.socket.as_ref().map(|s| s.to_string_lossy().into_owned());
    // Live again (a resumed session reuses its row), at its current socket.
    db.update_agent_session_address(&session.id, socket.as_deref(), None, None)?;
    session.address = socket;
    session.ended_at = None;
    drop(db);
    let delivery =
        if env.socket.is_some() { Delivery::ClaudeInbox } else { Delivery::ClaudeChannel };
    tracing::info!(target: "codemark::agent", session = %session.id, claude = ?env.session_id, ?delivery, db = %db_path.display(), "claude channel started");

    let via = ReplyVia {
        exe: codemark_exe.clone().unwrap_or_else(|| PathBuf::from("codemark")),
        db: absolute(db_path),
    };
    let out = Outbound::new(std::io::stdout());
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (out, stop, path, row) =
            (out.clone(), stop.clone(), db_path.to_path_buf(), session.clone());
        let env = env.clone();
        std::thread::spawn(move || {
            let res = runtime::watch_loop(
                &path,
                &row.id,
                runtime::WatchRole::Owner,
                stop,
                |events| {
                    for e in &events {
                        if let Some(socket) = &env.socket {
                            let text = claude_inbox::envelope(e, &row, &via);
                            match claude_inbox::send(socket, env.token.as_deref(), &text) {
                                Ok(()) => {
                                    tracing::info!(target: "codemark::agent", delivery = %e.delivery_id, "reply written to own claude inbox");
                                    continue;
                                }
                                Err(err) => {
                                    tracing::warn!(target: "codemark::agent", delivery = %e.delivery_id, error = %err, "own inbox send failed; using the channel");
                                }
                            }
                        }
                        out.notify("notifications/claude/channel", channel_params(e))
                            .map_err(|e| codemark_core::error::Error::Operation(e.to_string()))?;
                    }
                    Ok(())
                },
            );
            if let Err(e) = res {
                tracing::error!(target: "codemark::agent", error = %e, "channel watcher stopped");
            }
        })
    };

    let server = AgentServer::new(db_path, session.clone(), codemark_exe, delivery)?;
    let served = mcp::serve(std::io::stdin().lock(), &out, &server);
    stop.store(true, Ordering::Relaxed);
    let _ = watcher.join();
    server.db.end_agent_session(&session.id)?;
    served.map_err(|e| codemark_core::error::Error::Operation(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::tests::seeded;
    use codemark_core::engine::bookmark::BookmarkComment;

    #[test]
    fn channel_params_carry_routing_meta_and_thread() {
        let (db, session, root) = seeded();
        let reply = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&root.bookmark_id, "daniel", "Why not the lexer?")
        };
        db.insert_reply_with_delivery(&reply, &root.id).unwrap();
        let e = runtime::claim_pending(&db, &session.id).unwrap().remove(0);
        let p = channel_params(&e);
        assert_eq!(p["meta"]["thread_id"], root.id);
        let content = p["content"].as_str().unwrap();
        assert!(content.contains("daniel replied"), "{content}");
        assert!(content.contains("src/parser.rs"), "{content}");
        assert!(content.contains("> claude: This arm swallows EOF."), "{content}");
        for key in p["meta"].as_object().unwrap().keys() {
            assert!(key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'), "{key}");
        }
    }
}
