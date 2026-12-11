//! The codemark MCP server an agent spawns: its tools, and how the agent
//! learns about replies.
//!
//! Every agent gets the same tools (`codemark_comment`, `codemark_reply`,
//! `codemark_bind_thread`, `codemark_inbox`). How replies reach it depends on
//! the session:
//!
//! - Claude Code (v2.1.224+): the server joins the session's row (keyed by
//!   `CLAUDE_CODE_SESSION_ID`, shared with registry discovery) and records
//!   its inbox socket. Replies are written to that inbox by whichever codemark
//!   process dispatches them, and arrive as messages from `@codemark`.
//! - Any other MCP client (Codex, Gemini CLI, opencode, Cursor…): nothing is
//!   pushed. The agent calls `codemark_inbox`, and the TUI says "waiting for
//!   its next turn" until it does.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use codemark_core::engine::agent::AgentSession;
use codemark_core::error::{Error, Result};
use codemark_core::storage::db::Database;

use crate::claude_inbox::{self, ClaudeEnv};
use crate::mcp::{self, Handler, Outbound, arg_str};
use crate::runtime;

const ANSWERING: &str = "Each one is a person answering a comment you left on bookmarked \
code, or a comment that @mentions you by name. Read the code at that location if you need to, then answer with the codemark_reply \
tool, passing the thread_id and its delivery_id. Keep answers short, like a code-review reply. If you change \
code because of a reply, say so in your answer.";

fn starting_threads(session_id: &str) -> String {
    format!(
        "To start a thread the user can answer, use codemark_comment (bookmark_id, body, \
optional range). Threads you create with the codemark CLI are yours too when you pass \
--session {session_id} to `codemark comment add`; codemark_bind_thread takes over an \
existing thread (say, one the user started for you)."
    )
}

fn instructions(session: &AgentSession) -> String {
    let receiving = if session.address.is_some() {
        "Receiving replies: they arrive on their own as messages from another session named \
@codemark (\"Message from @codemark\"), each with the thread_id and delivery_id. You don't \
need to poll; call codemark_inbox only if the user says a reply went missing."
            .to_string()
    } else {
        format!(
            "Receiving replies: replies are not pushed to you. Call codemark_inbox when you \
start working in this repository, and again whenever the user mentions a codemark comment, \
thread or reply; until you do, the user sees \"waiting for {name}'s next turn\".",
            name = session.display_name()
        )
    };
    format!(
        "Codemark delivers replies to code comments you wrote in this session. {ANSWERING}\n\n\
{receiving}\n\n{}",
        starting_threads(&session.id)
    )
}

/// The MCP handler: the codemark tools for one agent session.
pub struct AgentServer {
    pub(crate) db: Database,
    db_path: PathBuf,
    session: AgentSession,
    /// The codemark binary, for `codemark_comment` (anchoring lives in the
    /// CLI). `None` disables the tool.
    codemark_exe: Option<PathBuf>,
}

impl AgentServer {
    pub fn new(
        db_path: &Path,
        session: AgentSession,
        codemark_exe: Option<PathBuf>,
    ) -> Result<Self> {
        Ok(Self {
            db: Database::open(db_path)?,
            db_path: db_path.to_path_buf(),
            session,
            codemark_exe,
        })
    }

    pub fn session(&self) -> &AgentSession {
        &self.session
    }

    fn reply(&self, args: &Value) -> std::result::Result<String, String> {
        let thread = arg_str(args, "thread_id")?;
        let body = arg_str(args, "body")?;
        let delivery = args.get("delivery_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
        let c = runtime::answer(&self.db, &self.session, thread, body, delivery)
            .map_err(|e| e.to_string())?;
        Ok(format!("Replied in thread {} (comment {}).", c.parent_id.unwrap_or_default(), c.id))
    }

    fn bind(&self, args: &Value) -> std::result::Result<String, String> {
        let id = arg_str(args, "comment_id")?;
        let root = runtime::thread_root(&self.db, id).map_err(|e| e.to_string())?;
        self.db.bind_agent_thread(&root.id, &self.session.id).map_err(|e| e.to_string())?;
        Ok(format!("Thread {} is now yours: replies to it reach this session.", root.id))
    }

    fn inbox(&self) -> std::result::Result<String, String> {
        // Asking for replies is a sign of life for a session nothing pushes to.
        let _ = self.db.heartbeat_agent_session(&self.session.id);
        let events = runtime::open_events(&self.db, &self.session.id).map_err(|e| e.to_string())?;
        if events.is_empty() {
            return Ok("No pending replies.".into());
        }
        let parts: Vec<String> = events
            .iter()
            .map(|e| {
                format!(
                    "[thread_id={} delivery_id={}]\n{}",
                    e.thread_id,
                    e.delivery_id,
                    runtime::describe_event(e)
                )
            })
            .collect();
        Ok(parts.join("\n\n---\n\n"))
    }

    fn comment(&self, args: &Value) -> std::result::Result<String, String> {
        let exe = self.codemark_exe.as_ref().ok_or("codemark_comment is unavailable")?;
        let bookmark = arg_str(args, "bookmark_id")?;
        let body = arg_str(args, "body")?;
        let mut cmd = std::process::Command::new(exe);
        // `--body=…` keeps a body that starts with `-` a value.
        cmd.args(["comment", "add", bookmark, &format!("--body={body}")])
            .arg("--created-by")
            .arg(self.session.display_name())
            .arg("--session")
            .arg(&self.session.id)
            .arg("--db")
            .arg(&self.db_path);
        if let Some(range) = args.get("range").and_then(Value::as_str).filter(|r| !r.is_empty()) {
            cmd.args(["--range", range]);
        }
        let out = cmd.output().map_err(|e| format!("failed to run codemark: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        if out.status.success() { Ok(text) } else { Err(text) }
    }
}

impl Handler for AgentServer {
    fn capabilities(&self) -> Value {
        json!({"tools": {}})
    }

    fn instructions(&self) -> Option<String> {
        Some(instructions(&self.session))
    }

    fn server_name(&self) -> &str {
        "codemark"
    }

    fn tools(&self) -> Vec<Value> {
        let mut tools = vec![
            json!({
                "name": "codemark_reply",
                "description": "Answer a codemark comment thread, using the thread_id and delivery_id of a reply you received (from codemark_inbox or a message from @codemark).",
                "inputSchema": {"type": "object", "properties": {
                    "thread_id": {"type": "string", "description": "Thread (root comment) id"},
                    "body": {"type": "string", "description": "Markdown answer"},
                    "delivery_id": {"type": "string", "description": "The delivery_id of the comment you are answering, when you have one: later comments on the thread stay open for you"}
                }, "required": ["thread_id", "body"]}
            }),
            json!({
                "name": "codemark_bind_thread",
                "description": "Take over an existing codemark comment thread: replies to it will reach this session.",
                "inputSchema": {"type": "object", "properties": {
                    "comment_id": {"type": "string", "description": "Any comment id in the thread (full or prefix)"}
                }, "required": ["comment_id"]}
            }),
            json!({
                "name": "codemark_inbox",
                "description": "Fetch replies to your codemark threads that you have not answered yet.",
                "inputSchema": {"type": "object", "properties": {}}
            }),
        ];
        if self.codemark_exe.is_some() {
            tools.push(json!({
                "name": "codemark_comment",
                "description": "Comment on a bookmark, optionally on one node inside it, as a thread the user can answer.",
                "inputSchema": {"type": "object", "properties": {
                    "bookmark_id": {"type": "string"},
                    "body": {"type": "string", "description": "Markdown comment"},
                    "range": {"type": "string", "description": "Optional line range in the bookmark's file: 42, 42-67 or 10:5-12:20"}
                }, "required": ["bookmark_id", "body"]}
            }));
        }
        tools
    }

    fn call_tool(&self, name: &str, args: &Value) -> std::result::Result<String, String> {
        tracing::debug!(target: "codemark::agent", tool = name, session = %self.session.id, "tool call");
        match name {
            "codemark_reply" => self.reply(args),
            "codemark_bind_thread" => self.bind(args),
            "codemark_inbox" => self.inbox(),
            "codemark_comment" => self.comment(args),
            _ => Err(format!("unknown tool: {name}")),
        }
    }
}

/// Run the MCP server for an agent of `kind` on stdio until the client
/// closes stdin. The session stays live while the server runs, and ends with
/// it. Under Claude Code the session is the Claude session's own row (shared
/// with registry discovery), with its inbox socket, so replies are pushed
/// there; anywhere else the agent pulls them with `codemark_inbox`.
pub fn run_pull(
    db_path: &Path,
    kind: &str,
    label: Option<String>,
    codemark_exe: Option<PathBuf>,
) -> Result<()> {
    let db = Database::open(db_path)?;
    // Only a server Claude Code itself spawned (`agent mcp claude`) is the
    // Claude session's: any agent started from a Claude Code terminal (an
    // opencode or pi launched by Claude, a pane it opened) inherits
    // CLAUDE_CODE_SESSION_ID too, and must not take over that session's row.
    let claude = if is_claude_kind(kind) { ClaudeEnv::from_env() } else { ClaudeEnv::default() };
    let session = match &claude.session_id {
        Some(id) => {
            let mut fresh = AgentSession::new(claude_inbox::KIND, label.or(Some("claude".into())));
            fresh.external_ref = Some(id.clone());
            let mut row = db.get_or_insert_agent_session_by_external_ref(&fresh)?;
            let socket = claude.socket.as_ref().map(|s| s.to_string_lossy().into_owned());
            db.update_agent_session_address(&row.id, socket.as_deref(), None, None)?;
            // Without a socket nothing pushes to it: the row must say so, or
            // the TUI shows its comments as sending until it pulls them.
            db.set_agent_session_push(&row.id, socket.is_some())?;
            row.push = socket.is_some();
            row.address = socket;
            row.ended_at = None;
            row
        }
        None => runtime::register_session(&db, kind, label, None, false)?,
    };
    drop(db);
    tracing::info!(target: "codemark::agent", session = %session.id, kind = %session.kind, inbox = session.address.is_some(), db = %db_path.display(), "mcp server started");

    let stop = Arc::new(AtomicBool::new(false));
    let heartbeat = {
        let (stop, path, sid) = (stop.clone(), db_path.to_path_buf(), session.id.clone());
        std::thread::spawn(move || heartbeat_loop(&path, &sid, &stop))
    };

    let server = AgentServer::new(db_path, session, codemark_exe)?;
    let out = Outbound::new(std::io::stdout());
    let served = mcp::serve(std::io::stdin().lock(), &out, &server);
    stop.store(true, Ordering::Relaxed);
    let _ = heartbeat.join();
    // A Claude session outlives its MCP server (it can be restarted);
    // registry discovery ends that row when the Claude session itself goes.
    if server.session.address.is_none() {
        server.db.end_agent_session(&server.session.id)?;
    }
    tracing::info!(target: "codemark::agent", session = %server.session.id, "mcp server stopped");
    served.map_err(|e| Error::Operation(e.to_string()))
}

/// Whether `kind` names Claude Code (`agent mcp claude`).
fn is_claude_kind(kind: &str) -> bool {
    matches!(kind.to_ascii_lowercase().as_str(), "claude" | "claude-code")
}

/// Keep `session_id` live until `stop` is set.
fn heartbeat_loop(db_path: &Path, session_id: &str, stop: &AtomicBool) {
    let db = match Database::open(db_path) {
        Ok(db) => db,
        Err(e) => {
            tracing::error!(target: "codemark::agent", error = %e, "heartbeat could not open the database");
            return;
        }
    };
    let mut last = std::time::Instant::now();
    while !stop.load(Ordering::Relaxed) {
        if last.elapsed() >= runtime::HEARTBEAT_INTERVAL {
            if let Err(e) = db.heartbeat_agent_session(session_id) {
                tracing::warn!(target: "codemark::agent", error = %e, "heartbeat failed");
            }
            last = std::time::Instant::now();
        }
        std::thread::sleep(runtime::POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::tests::seeded;
    use codemark_core::engine::bookmark::BookmarkComment;

    fn server(exe: Option<&str>) -> (AgentServer, AgentSession) {
        let (db, session, _) = seeded();
        let s = AgentServer {
            db,
            db_path: PathBuf::from("/repo it/.codemark/codemark.db"),
            session: session.clone(),
            codemark_exe: exe.map(PathBuf::from),
        };
        (s, session)
    }

    #[test]
    fn pull_instructions_point_at_the_inbox() {
        let (mut s, _) = server(Some("/bin/codemark"));
        s.session.address = None;
        let text = s.instructions().unwrap();
        assert!(text.contains("codemark_inbox"), "{text}");
        assert!(text.contains("not pushed"), "{text}");
        assert!(s.capabilities().get("experimental").is_none());
    }

    #[test]
    fn an_inbox_session_is_told_replies_arrive_on_their_own() {
        let (mut s, _) = server(None);
        s.session.address = Some("/tmp/cc-socks/1.sock".into());
        let text = s.instructions().unwrap();
        assert!(text.contains("Message from @codemark"), "{text}");
        assert!(!text.contains("not pushed"), "{text}");
    }

    #[test]
    fn only_a_claude_server_claims_the_claude_session() {
        assert!(is_claude_kind("claude"));
        assert!(is_claude_kind("Claude-Code"));
        for other in ["opencode", "codex", "gemini", "pi", "pull"] {
            assert!(!is_claude_kind(other), "{other}");
        }
    }

    #[test]
    fn comment_tool_needs_the_binary() {
        let (s, _) = server(None);
        assert!(s.tools().iter().all(|t| t["name"] != "codemark_comment"));
        let (s, _) = server(Some("/bin/codemark"));
        assert!(s.tools().iter().any(|t| t["name"] == "codemark_comment"));
    }

    #[test]
    fn inbox_claims_a_reply_and_reply_answers_it() {
        let (s, session) = server(None);
        let root = s.db.list_comments_for_bookmark("bm-1").unwrap().remove(0);
        let reply = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&root.bookmark_id, "daniel", "Why not the lexer?")
        };
        s.db.insert_reply_with_delivery(&reply, &root.id).unwrap();

        let text = s.call_tool("codemark_inbox", &json!({})).unwrap();
        assert!(text.contains(&format!("[thread_id={} delivery_id=", root.id)), "{text}");
        assert!(text.contains("Why not the lexer?"), "{text}");

        s.call_tool("codemark_reply", &json!({"thread_id": root.id, "body": "It can't see EOF."}))
            .unwrap();
        let state = s.db.agent_thread_states(&[root.id.as_str()]).unwrap();
        let latest = state[&root.id].latest.as_ref().unwrap();
        assert_eq!(latest.status, codemark_core::engine::agent::DeliveryStatus::Answered);
        assert_eq!(state[&root.id].session.id, session.id);
        assert_eq!(s.call_tool("codemark_inbox", &json!({})).unwrap(), "No pending replies.");
    }
}
