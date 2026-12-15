//! Claude Code's cross-session inbox as a delivery transport.
//!
//! Every Claude Code session (v2.1.224+) binds an inbox socket that other
//! local processes can write to; see
//! <https://code.claude.com/docs/en/cross-session-messaging>. A message
//! arrives in the session as a message from another session: an idle session
//! starts a turn with it, a busy one reads it between tool calls.
//!
//! What is documented: the socket, the optional `{"type":"auth"}` first line,
//! the inbound controls (`crossSessionInbound`). What is not, and is read
//! here from Claude Code's own files:
//!
//! - the registry, `~/.claude/sessions/<pid>.json`, which names each running
//!   session's id, cwd, name, status and `messagingSocketPath`;
//! - the token file, `~/.claude/sessions/<pid>.<sha256(socket path)>.key`;
//! - the message frame, `{"type":"user","message":{"role":"user","content":…}}`;
//! - the `<cross-session-message from-name=…>` wrapper that names the sender.
//!
//! A session found here becomes an `agent_sessions` row (kind `claude-code`,
//! `external_ref` = its session id, `address` = its socket), so @mentions,
//! thread ownership and the TUI's status row work as for any other agent.
//! [`dispatch`] claims queued deliveries for such rows and writes them to the
//! socket; the agent answers with `codemark comment reply --session`.
//!
//! The same frame is codemark's push transport for every agent: an agent
//! extension (pi's, opencode's plugin) listens on a socket of its own,
//! speaking this frame without the auth line, and registers it with
//! `codemark agent register --address <socket> --pid <pid>`. [`dispatch`]
//! sends to any session with an address; [`sync`] drops addresses whose
//! socket or process is gone and keeps the live ones' heartbeats fresh.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use codemark_core::engine::agent::{AgentSession, DeliveryStatus};
use codemark_core::error::{Error, Result};
use codemark_core::storage::db::Database;

use crate::runtime::{self, DeliveryEvent};

/// Session kind recorded for Claude Code.
pub const KIND: &str = "claude-code";

/// The Claude Code session a process runs under, from the environment
/// Claude Code gives its children (an MCP server, a hook, a Bash command):
/// the session id (the registry's `sessionId`) and its inbox socket.
#[derive(Debug, Clone, Default)]
pub struct ClaudeEnv {
    pub session_id: Option<String>,
    pub socket: Option<PathBuf>,
}

impl ClaudeEnv {
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Self {
            session_id: var("CLAUDE_CODE_SESSION_ID"),
            socket: var("CLAUDE_CODE_MESSAGING_SOCKET").map(PathBuf::from),
        }
    }
}
/// The registry protocol this module speaks (`peerProtocol` in the registry).
const PEER_PROTOCOL: u64 = 1;
/// How many leading characters of a session id a derived label carries:
/// the id's first group, as `/status` shows it.
const SESSION_ID_PREFIX: usize = 8;
/// The name a delivered message shows as its sender (`Message from @codemark`).
const SENDER_NAME: &str = "codemark";
const WRAPPER_TAG: &str = "cross-session-message";

/// One running Claude Code session, as its registry file describes it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ClaudeSession {
    pub pid: u32,
    pub session_id: String,
    pub cwd: PathBuf,
    pub name: Option<String>,
    /// Whether Claude Code made `name` up (`true`, its `nameSource` is
    /// `derived`) rather than the user choosing it with `/rename`.
    pub name_derived: bool,
    /// `idle` or `busy`, as Claude Code last wrote it.
    pub status: Option<String>,
    pub socket: PathBuf,
}

impl ClaudeSession {
    /// The name to show and to @mention. A name the user chose (`/rename`)
    /// is kept. A name Claude Code made up (`<dir>-<random byte>`) keeps its
    /// directory part but ends in the session id's first characters instead,
    /// so `@codemark-c3566618` can be matched against `/status`. With no
    /// name at all, the pid.
    pub fn label(&self) -> String {
        let id = self.session_id.get(..SESSION_ID_PREFIX).unwrap_or(&self.session_id);
        match &self.name {
            Some(name) if self.name_derived && !id.is_empty() => {
                let base = name.rsplit_once('-').map_or(name.as_str(), |(base, _)| base);
                let base = if base.is_empty() { "claude" } else { base };
                format!("{base}-{id}")
            }
            Some(name) => name.clone(),
            None => format!("claude-{}", self.pid),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryEntry {
    pid: u32,
    session_id: String,
    cwd: Option<PathBuf>,
    name: Option<String>,
    name_source: Option<String>,
    status: Option<String>,
    kind: Option<String>,
    peer_protocol: Option<u64>,
    messaging_socket_path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeyFile {
    peer_token: String,
}

/// `~/.claude/sessions`, or `$CLAUDE_CONFIG_DIR/sessions`.
pub fn registry_dir() -> Option<PathBuf> {
    let base = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))?;
    Some(base.join("sessions"))
}

/// Every running Claude Code session with an inbox, read from `dir`.
/// Entries whose process is gone, that speak another protocol, or that have
/// no socket are skipped.
pub fn list_sessions_in(dir: &Path) -> Vec<ClaudeSession> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Ok(e) = serde_json::from_str::<RegistryEntry>(&text) else {
            tracing::debug!(target: "codemark::agent", path = %path.display(), "unreadable claude registry entry");
            continue;
        };
        if e.peer_protocol.is_some_and(|p| p != PEER_PROTOCOL) {
            tracing::debug!(target: "codemark::agent", pid = e.pid, protocol = ?e.peer_protocol, "claude session speaks another peer protocol");
            continue;
        }
        if e.kind.as_deref().is_some_and(|k| k != "interactive" && k != "bg") {
            continue;
        }
        let (Some(socket), Some(cwd)) = (e.messaging_socket_path, e.cwd) else { continue };
        if !process_alive(e.pid) || !socket.exists() {
            continue;
        }
        out.push(ClaudeSession {
            pid: e.pid,
            session_id: e.session_id,
            cwd,
            name: e.name,
            name_derived: e.name_source.as_deref() == Some("derived"),
            status: e.status,
            socket,
        });
    }
    out.sort_by_key(ClaudeSession::label);
    out
}

/// Every running Claude Code session with an inbox.
pub fn list_sessions() -> Vec<ClaudeSession> {
    registry_dir().map(|d| list_sessions_in(&d)).unwrap_or_default()
}

/// The sessions working in the repo at `project_root`: in it, in a folder
/// under it (`.worktrees/…`), or in another worktree of the same repo.
pub fn sessions_for_repo(sessions: Vec<ClaudeSession>, project_root: &Path) -> Vec<ClaudeSession> {
    // A relative root (`--db .codemark/codemark.db` yields an empty one)
    // would prefix every path; resolve it against the current directory.
    let root = if project_root.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_default()
    } else {
        absolute(project_root)
    };
    let root = canonical(&root);
    let root_common = git_common_dir(&root);
    sessions
        .into_iter()
        .filter(|s| {
            let cwd = canonical(&s.cwd);
            cwd.starts_with(&root) || (root_common.is_some() && git_common_dir(&cwd) == root_common)
        })
        .collect()
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// `git rev-parse --git-common-dir` for `dir`, cached per directory: the TUI
/// asks on a timer and a worktree's repo doesn't change under it.
fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<PathBuf>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().ok().and_then(|c| c.get(dir).cloned()) {
        return hit;
    }
    let found = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| canonical(Path::new(String::from_utf8_lossy(&o.stdout).trim())));
    tracing::trace!(target: "codemark::agent", dir = %dir.display(), common = ?found, "git common dir");
    if let Ok(mut c) = cache.lock() {
        c.insert(dir.to_path_buf(), found.clone());
    }
    found
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    // Signal 0 checks existence; EPERM means it exists but isn't ours.
    // SAFETY: kill(2) with signal 0 sends nothing.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    true
}

/// The session's inbox token, if its key file is readable. Optional on macOS
/// and Linux, required on native Windows (not supported here yet).
fn token_for(dir: &Path, s: &ClaudeSession) -> Option<String> {
    let hash = hex(&Sha256::digest(s.socket.to_string_lossy().as_bytes()));
    let exact = dir.join(format!("{}.{hash}.key", s.pid));
    let read = |p: &Path| {
        std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<KeyFile>(&t).ok())
    };
    if let Some(k) = read(&exact) {
        return Some(k.peer_token);
    }
    // The name scheme is Claude Code's; fall back to any key for the pid.
    let prefix = format!("{}.", s.pid);
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .find_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.starts_with(&prefix) && name.ends_with(".key")).then(|| read(&e.path())).flatten()
        })
        .map(|k| k.peer_token)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// How long a send may wait to connect, and then to write.
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// Sockets with a connection attempt still running. A stalled receiver
/// (full backlog) blocks `connect`; retries must not pile up one helper
/// thread per attempt.
#[cfg(unix)]
static CONNECTING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Connect to `socket`, giving up after `timeout`. `UnixStream::connect`
/// has no timeout of its own and blocks while a stalled listener's backlog
/// is full; the attempt runs on a helper thread that is left to finish, and
/// while it is still running further attempts on that socket fail at once.
#[cfg(unix)]
fn connect(socket: &Path, timeout: Duration) -> std::io::Result<std::os::unix::net::UnixStream> {
    {
        let mut busy =
            CONNECTING.lock().map_err(|_| std::io::Error::other("connect lock poisoned"))?;
        if busy.iter().any(|p| p == socket) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!("an earlier connection to {} is still pending", socket.display()),
            ));
        }
        busy.push(socket.to_path_buf());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let path = socket.to_path_buf();
    std::thread::spawn(move || {
        let result = std::os::unix::net::UnixStream::connect(&path);
        if let Ok(mut busy) = CONNECTING.lock() {
            busy.retain(|p| p != &path);
        }
        let _ = tx.send(result);
    });
    rx.recv_timeout(timeout).unwrap_or_else(|_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no answer from {} within {timeout:?}", socket.display()),
        ))
    })
}

/// Write `content` to the session's inbox as one user message, queued for
/// its next turn (`priority: next`; a busy session reads it between tool
/// calls). Returns once the frame is written: the inbox sends no answer, and
/// its inbound controls may still hold or drop the message.
#[cfg(unix)]
pub fn send(socket: &Path, token: Option<&str>, content: &str) -> std::io::Result<()> {
    let mut stream = connect(socket, SEND_TIMEOUT)?;
    stream.set_write_timeout(Some(SEND_TIMEOUT))?;
    let mut payload = String::new();
    if let Some(token) = token {
        payload.push_str(&serde_json::json!({"type": "auth", "token": token}).to_string());
        payload.push('\n');
    }
    let frame = serde_json::json!({
        "type": "user",
        "message": {"role": "user", "content": content},
        "priority": "next",
        "msg_id": uuid::Uuid::new_v4().to_string(),
    });
    payload.push_str(&frame.to_string());
    payload.push('\n');
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;
    stream.shutdown(std::net::Shutdown::Write)?;
    Ok(())
}

#[cfg(not(unix))]
pub fn send(_socket: &Path, _token: Option<&str>, _content: &str) -> std::io::Result<()> {
    Err(std::io::Error::other("the Claude Code inbox transport is unix-only for now"))
}

/// How to reach codemark from the agent's shell: this binary and database,
/// spelled out so the answer lands even when `codemark` on PATH is another
/// version or the agent runs in another worktree.
#[derive(Debug, Clone)]
pub struct ReplyVia {
    pub exe: PathBuf,
    pub db: PathBuf,
}

impl ReplyVia {
    /// This process's own binary and `db`. A standalone `codemark-tui` has
    /// no `comment reply`, so it points at the `codemark` beside it (or on
    /// PATH) instead.
    pub fn current(db: &Path) -> Self {
        let exe = std::env::current_exe().ok();
        let is_tui = exe
            .as_deref()
            .and_then(|e| e.file_stem())
            .is_some_and(|s| s.to_string_lossy().starts_with("codemark-tui"));
        let exe = match exe {
            Some(e) if is_tui => {
                let sibling = e.with_file_name(format!("codemark{}", std::env::consts::EXE_SUFFIX));
                if sibling.exists() { sibling } else { PathBuf::from("codemark") }
            }
            Some(e) => e,
            None => PathBuf::from("codemark"),
        };
        Self { exe, db: absolute(db) }
    }
}

/// `p` as an absolute path: the reply command runs in the agent's shell,
/// whose working directory may be another worktree, where a relative
/// `.codemark/codemark.db` would name a different database.
pub fn absolute(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).or_else(|_| std::path::absolute(p)).unwrap_or_else(|_| p.to_path_buf())
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-:".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The author slug an agent's answers carry: `claude` for Claude Code,
/// else the session's kind (`pi`, `opencode`, ...).
fn author_slug(kind: &str) -> &str {
    if kind == KIND { "claude" } else { kind }
}

/// What the session reads: the comment, the thread so far, and the exact
/// command that answers it, wrapped as a message from `codemark`.
pub fn envelope(event: &DeliveryEvent, session: &AgentSession, via: &ReplyVia) -> String {
    let command = format!(
        "{} --db {} comment reply {} --session {} --delivery {} --created-by {} --body \"<your answer>\"",
        shell_quote(&via.exe.to_string_lossy()),
        shell_quote(&via.db.to_string_lossy()),
        event.thread_id,
        session.id,
        event.delivery_id,
        shell_quote(author_slug(&session.kind)),
    );
    let body = format!(
        "{}\n\nThis is a code-review comment from codemark, sent to this session by the user. \
         Read the code at that location if you need to, then answer in the thread with:\n\n{command}\n\n\
         (or the codemark_reply tool with thread_id={} and delivery_id={} if you have it). Keep the answer short, like a \
         code-review reply, and say so if you change code because of it.",
        runtime::describe_event(event),
        event.thread_id,
        event.delivery_id,
    );
    // The wrapper must close exactly once, after the body.
    let body = body.replace(&format!("</{WRAPPER_TAG}>"), &format!("</ {WRAPPER_TAG}>"));
    format!("<{WRAPPER_TAG} from-name=\"{SENDER_NAME}\">\n{body}\n</{WRAPPER_TAG}>")
}

/// Mirror the repo's running Claude Code sessions into `agent_sessions`:
/// each gets (or keeps) a row keyed by its session id, with its socket as
/// the address and a fresh heartbeat; rows whose Claude session is gone lose
/// their address and end. Returns the live rows, in `sessions` order.
pub fn sync(db: &Database, sessions: &[ClaudeSession]) -> Result<Vec<AgentSession>> {
    let mut live = Vec::with_capacity(sessions.len());
    for s in sessions {
        let socket = s.socket.to_string_lossy();
        let label = s.label();
        let mut fresh = AgentSession::new(KIND, Some(label.clone()));
        fresh.external_ref = Some(s.session_id.clone());
        fresh.pid = Some(s.pid.into());
        fresh.address = Some(socket.to_string());
        let row = db.get_or_insert_agent_session_by_external_ref(&fresh)?;
        if row.id == fresh.id {
            tracing::debug!(target: "codemark::agent", session = %row.id, claude = %s.session_id, %label, "claude session registered from its inbox");
        }
        db.update_agent_session_address(&row.id, Some(&socket), Some(&label), Some(s.pid.into()))?;
        live.push(db.get_agent_session(&row.id)?.unwrap_or(row));
    }
    // A session with an inbox address whose Claude session is gone.
    for row in db.list_agent_sessions(false)? {
        let gone = row.kind == KIND
            && row.address.is_some()
            && !sessions.iter().any(|s| row.external_ref.as_deref() == Some(&s.session_id));
        if gone {
            db.update_agent_session_address(&row.id, None, None, None)?;
            db.end_agent_session(&row.id)?;
            tracing::debug!(target: "codemark::agent", session = %row.id, "claude session gone; inbox address dropped");
        }
    }
    sweep_endpoints(db)?;
    Ok(live)
}

/// Whether a registered (non-Claude) endpoint is still served: its socket
/// file exists and its process, when recorded, is running.
fn endpoint_alive(session: &AgentSession) -> bool {
    let Some(address) = session.address.as_deref() else { return false };
    let pid_ok = session.pid.and_then(|p| u32::try_from(p).ok()).is_none_or(process_alive);
    pid_ok && Path::new(address).exists()
}

/// Sessions an agent extension registered with its own socket have no
/// process of codemark's beating for them: a running endpoint is their sign
/// of life. Refresh the heartbeat of each one still served and end the rest.
fn sweep_endpoints(db: &Database) -> Result<()> {
    for row in db.list_agent_sessions(false)? {
        if row.kind == KIND || row.address.is_none() {
            continue;
        }
        if endpoint_alive(&row) {
            db.heartbeat_agent_session(&row.id)?;
        } else {
            // A killed extension leaves its socket file behind; with its
            // process gone nothing serves it.
            if let Some(address) = row.address.as_deref()
                && row.pid.and_then(|p| u32::try_from(p).ok()).is_some_and(|p| !process_alive(p))
            {
                let _ = std::fs::remove_file(address);
            }
            db.update_agent_session_address(&row.id, None, None, None)?;
            db.end_agent_session(&row.id)?;
            tracing::debug!(target: "codemark::agent", session = %row.id, kind = %row.kind, "agent endpoint gone; session ended");
        }
    }
    Ok(())
}

/// What [`dispatch`] did with one delivery.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Dispatched {
    pub delivery_id: String,
    pub session: String,
    pub thread_id: String,
    pub error: Option<String>,
}

/// Write every queued delivery for a session with an inbox address to that
/// inbox. A delivery is claimed (queued → delivered) before it is sent, so
/// two dispatchers can't both send it; a failed send marks it failed.
pub fn dispatch(db: &Database, via: &ReplyVia) -> Result<Vec<Dispatched>> {
    let dir = registry_dir();
    let mut out = Vec::new();
    for session in db.list_agent_sessions(false)? {
        let Some(address) = session.address.clone() else { continue };
        if db.deliveries_for_session(&session.id, DeliveryStatus::Queued)?.is_empty() {
            continue;
        }
        let socket = PathBuf::from(&address);
        // Only Claude Code's inbox takes a token; an extension's socket is
        // guarded by its file permissions.
        let token = dir.as_deref().filter(|_| session.kind == KIND).and_then(|d| {
            let pid = session.pid.and_then(|p| u32::try_from(p).ok())?;
            let probe = ClaudeSession {
                pid,
                session_id: String::new(),
                cwd: PathBuf::new(),
                name: None,
                name_derived: false,
                status: None,
                socket: socket.clone(),
            };
            token_for(d, &probe)
        });
        for event in runtime::claim_pending(db, &session.id)? {
            let text = envelope(&event, &session, via);
            let result = send(&socket, token.as_deref(), &text);
            let error = result.as_ref().err().map(|e| e.to_string());
            match &error {
                None => {
                    tracing::info!(target: "codemark::agent", delivery = %event.delivery_id, session = %session.display_name(), socket = %address, bytes = text.len(), "delivered to claude inbox");
                }
                Some(e) => {
                    // The socket still there means a passing failure (a busy
                    // or paused process): put the delivery back so the
                    // session's own adapter (which can fall back to its
                    // channel) or the next run picks it up. A vanished
                    // socket is a session gone; that one fails.
                    let retry = socket.exists();
                    tracing::warn!(target: "codemark::agent", delivery = %event.delivery_id, socket = %address, error = %e, retry, "claude inbox send failed");
                    db.transition_delivery(
                        &event.delivery_id,
                        DeliveryStatus::Delivered,
                        if retry { DeliveryStatus::Queued } else { DeliveryStatus::Failed },
                        Some(&format!("inbox send failed: {e}")),
                    )?;
                }
            }
            out.push(Dispatched {
                delivery_id: event.delivery_id,
                session: session.display_name().to_string(),
                thread_id: event.thread_id,
                error,
            });
        }
    }
    Ok(out)
}

/// [`sync`] the repo's Claude sessions, then [`dispatch`]. The one call the
/// TUI and CLI make; errors reading Claude's files only shrink the list.
pub fn sync_and_dispatch(db: &Database, project_root: &Path) -> Result<Vec<Dispatched>> {
    let sessions = sessions_for_repo(list_sessions(), project_root);
    sync(db, &sessions)?;
    dispatch(db, &ReplyVia::current(db.path()))
}

/// The session `target` names among `sessions`: its name, its pid, or a
/// prefix of its session id (or of its codemark session id).
pub fn find_session<'a>(
    sessions: &'a [(ClaudeSession, AgentSession)],
    target: &str,
) -> Result<&'a (ClaudeSession, AgentSession)> {
    let t = target.trim_start_matches('@');
    let matches: Vec<_> = sessions
        .iter()
        .filter(|(c, a)| {
            c.name.as_deref() == Some(t)
                || c.label() == t
                || c.pid.to_string() == t
                || (t.len() >= 4 && (c.session_id.starts_with(t) || a.id.starts_with(t)))
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => Err(Error::Input(format!(
            "no running Claude Code session in this repo matches {target:?} (see `codemark agent sessions`)"
        ))),
        _ => Err(Error::Input(format!(
            "{target:?} matches {} Claude Code sessions; use the pid or a session id prefix",
            matches.len()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::tests::seeded;
    use codemark_core::engine::bookmark::BookmarkComment;

    fn write_entry(dir: &Path, pid: u32, socket: &Path, cwd: &Path, name: &str) {
        let entry = serde_json::json!({
            "pid": pid, "sessionId": format!("sess-{pid}-0000"), "cwd": cwd,
            "kind": "interactive", "peerProtocol": 1, "name": name, "status": "idle",
            "messagingSocketPath": socket,
        });
        std::fs::write(dir.join(format!("{pid}.json")), entry.to_string()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn lists_live_sessions_with_a_socket_and_reads_their_token() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("1.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let me = std::process::id();
        write_entry(tmp.path(), me, &sock, tmp.path(), "codemark-47");
        // A dead pid and a session with no socket file are skipped.
        write_entry(tmp.path(), 999_999, &sock, tmp.path(), "ghost");
        write_entry(tmp.path(), 1, &tmp.path().join("missing.sock"), tmp.path(), "init");

        let found = list_sessions_in(tmp.path());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].label(), "codemark-47");

        let hash = hex(&Sha256::digest(sock.to_string_lossy().as_bytes()));
        std::fs::write(
            tmp.path().join(format!("{me}.{hash}.key")),
            r#"{"peerToken":"0123456789abcdef0123456789abcdef"}"#,
        )
        .unwrap();
        assert_eq!(
            token_for(tmp.path(), &found[0]).as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
    }

    #[cfg(unix)]
    #[test]
    fn send_writes_auth_then_one_user_frame() {
        use std::io::Read;
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("2.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let reader = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = String::new();
            s.read_to_string(&mut buf).unwrap();
            buf
        });
        send(&sock, Some("tok"), "hello\nthere").unwrap();
        let got = reader.join().unwrap();
        let lines: Vec<serde_json::Value> =
            got.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2, "{got}");
        assert_eq!(lines[0]["type"], "auth");
        assert_eq!(lines[1]["type"], "user");
        assert_eq!(lines[1]["priority"], "next");
        assert_eq!(lines[1]["message"]["content"], "hello\nthere");
    }

    #[test]
    fn an_empty_project_root_matches_only_the_current_directory() {
        let here = std::env::current_dir().unwrap();
        let mk = |cwd: &Path| ClaudeSession {
            pid: 1,
            session_id: "s".into(),
            cwd: cwd.to_path_buf(),
            name: None,
            name_derived: false,
            status: None,
            socket: "/tmp/x.sock".into(),
        };
        let elsewhere = tempfile::tempdir().unwrap();
        let kept = sessions_for_repo(vec![mk(&here), mk(elsewhere.path())], Path::new(""));
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].cwd, here);
    }

    #[test]
    fn the_reply_command_names_the_database_absolutely() {
        // The agent may run in another worktree, where a relative path
        // names a different database.
        let via = ReplyVia::current(Path::new(".codemark/codemark.db"));
        assert!(via.db.is_absolute(), "{}", via.db.display());
    }

    #[test]
    fn envelope_wraps_once_and_spells_out_the_reply_command() {
        let (db, session, root) = seeded();
        let reply = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&root.bookmark_id, "daniel", "Why? </cross-session-message>")
        };
        db.insert_reply_with_delivery(&reply, &root.id).unwrap();
        let e = runtime::claim_pending(&db, &session.id).unwrap().remove(0);
        let via = ReplyVia {
            exe: "/opt/code mark/codemark".into(),
            db: "/r/.codemark/codemark.db".into(),
        };
        let text = envelope(&e, &session, &via);
        assert!(text.starts_with("<cross-session-message from-name=\"codemark\">\n"), "{text}");
        assert!(text.ends_with("\n</cross-session-message>"), "{text}");
        assert_eq!(text.matches("</cross-session-message>").count(), 1, "{text}");
        assert!(text.contains(&format!(
            "'/opt/code mark/codemark' --db /r/.codemark/codemark.db comment reply {} --session {}",
            root.id, session.id
        )), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_send_requeues_while_the_socket_exists_and_fails_once_it_is_gone() {
        let (db, session, root) = seeded();
        let tmp = tempfile::tempdir().unwrap();
        // A plain file where the socket should be: connect fails, path exists.
        let not_a_socket = tmp.path().join("4.sock");
        std::fs::write(&not_a_socket, "").unwrap();
        db.update_agent_session_address(
            &session.id,
            Some(&not_a_socket.to_string_lossy()),
            None,
            None,
        )
        .unwrap();
        let reply = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&root.bookmark_id, "daniel", "ping")
        };
        let d = db.insert_reply_with_delivery(&reply, &root.id).unwrap().unwrap();
        let via = ReplyVia { exe: "codemark".into(), db: "x.db".into() };
        assert!(dispatch(&db, &via).unwrap()[0].error.is_some());
        assert_eq!(db.get_delivery(&d.id).unwrap().unwrap().status, DeliveryStatus::Queued);

        std::fs::remove_file(&not_a_socket).unwrap();
        dispatch(&db, &via).unwrap();
        assert_eq!(db.get_delivery(&d.id).unwrap().unwrap().status, DeliveryStatus::Failed);
    }

    #[test]
    fn a_derived_name_ends_in_the_session_id_prefix_a_chosen_one_is_kept() {
        let mk = |name: Option<&str>, derived: bool| ClaudeSession {
            pid: 490,
            session_id: "c3566618-95bf-4d11-83a0-834e6331ad55".into(),
            cwd: "/r".into(),
            name: name.map(Into::into),
            name_derived: derived,
            status: None,
            socket: "/tmp/x.sock".into(),
        };
        assert_eq!(mk(Some("codemark-f0"), true).label(), "codemark-c3566618");
        assert_eq!(mk(Some("my-repo-f0"), true).label(), "my-repo-c3566618");
        assert_eq!(mk(Some("f0"), true).label(), "f0-c3566618");
        assert_eq!(mk(Some("agent-messaging"), false).label(), "agent-messaging");
        assert_eq!(mk(None, false).label(), "claude-490");
    }

    #[cfg(unix)]
    #[test]
    fn the_registry_says_whether_claude_derived_the_name() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("1.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let me = std::process::id();
        let entry = serde_json::json!({
            "pid": me, "sessionId": "c3566618-95bf", "cwd": tmp.path(),
            "kind": "interactive", "peerProtocol": 1, "name": "codemark-f0",
            "nameSource": "derived", "messagingSocketPath": sock,
        });
        std::fs::write(tmp.path().join(format!("{me}.json")), entry.to_string()).unwrap();
        let found = list_sessions_in(tmp.path());
        assert_eq!(found[0].label(), "codemark-c3566618");
        // `@codemark-c3566618` finds it, as `@codemark-f0` still does.
        let pair = [(found[0].clone(), AgentSession::new(KIND, Some(found[0].label())))];
        assert!(find_session(&pair, "@codemark-c3566618").is_ok());
        assert!(find_session(&pair, "codemark-f0").is_ok());
    }

    #[test]
    fn sync_reuses_rows_by_session_id_and_ends_vanished_ones() {
        let (db, _, _) = seeded();
        let s = ClaudeSession {
            pid: 42,
            session_id: "1d5e7baf".into(),
            cwd: "/r".into(),
            name: Some("codemark-47".into()),
            name_derived: false,
            status: Some("idle".into()),
            socket: "/tmp/cc-socks/42.sock".into(),
        };
        let first = sync(&db, std::slice::from_ref(&s)).unwrap();
        let again = sync(&db, std::slice::from_ref(&s)).unwrap();
        assert_eq!(first[0].id, again[0].id);
        assert_eq!(again[0].address.as_deref(), Some("/tmp/cc-socks/42.sock"));
        assert_eq!(again[0].display_name(), "codemark-47");
        assert!(again[0].is_live());
        // The @mention name routes to it.
        assert_eq!(db.mentioned_session("codemark-47").unwrap().unwrap().id, first[0].id);

        sync(&db, &[]).unwrap();
        let gone = db.get_agent_session(&first[0].id).unwrap().unwrap();
        assert!(gone.ended_at.is_some() && gone.address.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn dispatch_claims_and_sends_queued_deliveries() {
        use std::io::Read;
        let (db, session, root) = seeded();
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("3.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        db.update_agent_session_address(&session.id, Some(&sock.to_string_lossy()), None, None)
            .unwrap();
        let reply = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&root.bookmark_id, "daniel", "ping")
        };
        let d = db.insert_reply_with_delivery(&reply, &root.id).unwrap().unwrap();
        let reader = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = String::new();
            s.read_to_string(&mut buf).unwrap();
            buf
        });
        let via = ReplyVia { exe: "codemark".into(), db: "x.db".into() };
        let sent = dispatch(&db, &via).unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].error.is_none(), "{:?}", sent[0].error);
        assert!(reader.join().unwrap().contains("ping"));
        assert_eq!(db.get_delivery(&d.id).unwrap().unwrap().status, DeliveryStatus::Delivered);
        // Nothing left to send.
        assert!(dispatch(&db, &via).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn sync_keeps_served_endpoints_and_ends_the_rest() {
        let (db, _, _) = seeded();
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("pi-1.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let register = |address: &Path, pid: i64| {
            let s = AgentSession::new("pi", Some("pi".into()));
            db.insert_agent_session(&s).unwrap();
            db.update_agent_session_address(
                &s.id,
                Some(&address.to_string_lossy()),
                None,
                Some(pid),
            )
            .unwrap();
            s.id
        };
        let served = register(&sock, i64::from(std::process::id()));
        let no_socket = register(&tmp.path().join("gone.sock"), i64::from(std::process::id()));

        sync(&db, &[]).unwrap();
        let row = |id: &str| db.get_agent_session(id).unwrap().unwrap();
        assert!(row(&served).ended_at.is_none() && row(&served).address.is_some());
        assert!(row(&no_socket).ended_at.is_some() && row(&no_socket).address.is_none());
    }

    #[test]
    fn the_reply_command_signs_as_the_agent() {
        let (_, session, _) = seeded();
        let pi = AgentSession { kind: "pi".into(), ..session.clone() };
        let claude = AgentSession { kind: KIND.into(), ..session };
        let event = DeliveryEvent {
            kind: "reply".into(),
            comment_id: "c".into(),
            delivery_id: "d".into(),
            session_id: "s".into(),
            thread_id: "t".into(),
            author: "daniel".into(),
            body: "ping".into(),
            bookmark: crate::runtime::BookmarkRef { id: "b".into(), file: "src/lib.rs".into() },
            anchor_hint: None,
            thread: vec![],
        };
        let via = ReplyVia { exe: "codemark".into(), db: "/x.db".into() };
        assert!(envelope(&event, &pi, &via).contains("--created-by pi "));
        assert!(envelope(&event, &claude, &via).contains("--created-by claude "));
    }
}
