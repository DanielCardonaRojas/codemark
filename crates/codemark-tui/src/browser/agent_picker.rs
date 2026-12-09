//! `a` on a comment thread: pick a running agent session and send it the
//! thread's latest comment.
//!
//! The list is every Claude Code session working in this repo (found through
//! its cross-session inbox, see `codemark_agents::claude_inbox`) plus every
//! other live agent session (MCP adapters, `agent register`). Picking one
//! hands it the thread when no agent owns it yet, queues the comment and,
//! for a Claude Code session, writes it to its inbox at once. Replies then
//! arrive like any agent answer.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Widget};

use codemark_agents::claude_inbox;
use codemark_core::engine::agent::{AgentSession, Delivery};
use codemark_core::storage::db::Database;

use super::BrowserLayout;

/// Databases with inbox work requested and not yet run, and whether a
/// worker is draining them. Keyed by path, so a request for one repo while
/// another's run is in flight is queued, not lost.
static INBOX_PENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static INBOX_RUNNING: AtomicBool = AtomicBool::new(false);

/// Mirror the repo's Claude Code sessions and write every queued delivery
/// for one to its inbox, on a background thread with its own connection:
/// socket writes must never stall the event loop (a paused Claude process
/// would freeze navigation). Its writes come from another connection, so
/// the TUI's `data_version` poll picks them up and reloads the step's
/// agent state, keeping heartbeats (and "offline") current.
pub(super) fn run_inbox_in_background(db_path: PathBuf) {
    if let Ok(mut pending) = INBOX_PENDING.lock()
        && !pending.contains(&db_path)
    {
        pending.push(db_path);
    }
    if INBOX_RUNNING.swap(true, Ordering::AcqRel) {
        return; // the running worker drains the queue
    }
    std::thread::spawn(|| {
        loop {
            let next =
                INBOX_PENDING.lock().ok().and_then(|mut p| (!p.is_empty()).then(|| p.remove(0)));
            match next {
                Some(path) => run_inbox(&path),
                None => {
                    INBOX_RUNNING.store(false, Ordering::Release);
                    // A request that queued between the empty check and the
                    // store found the flag still set; take it unless another
                    // worker already did.
                    let queued = INBOX_PENDING.lock().map(|p| !p.is_empty()).unwrap_or(false);
                    if !queued || INBOX_RUNNING.swap(true, Ordering::AcqRel) {
                        break;
                    }
                }
            }
        }
    });
}

fn run_inbox(db_path: &std::path::Path) {
    let db = match Database::open(db_path) {
        Ok(db) => db,
        Err(e) => {
            tracing::debug!(target: "codemark::agent", error = %e, db = %db_path.display(), "claude inbox run could not open the database");
            return;
        }
    };
    let root = codemark_core::storage::Workspace::project_root(&db);
    match claude_inbox::sync_and_dispatch(&db, &root) {
        Ok(sent) => {
            for d in &sent {
                match &d.error {
                    None => {
                        tracing::debug!(target: "codemark::agent", delivery = %d.delivery_id, session = %d.session, "written to claude inbox")
                    }
                    Some(e) => {
                        tracing::warn!(target: "codemark::agent", delivery = %d.delivery_id, session = %d.session, error = %e, "claude inbox send failed")
                    }
                }
            }
        }
        Err(e) => tracing::debug!(target: "codemark::agent", error = %e, "claude inbox run failed"),
    }
}

/// One session the picker offers.
#[derive(Debug, Clone)]
pub struct PickerSession {
    pub session: AgentSession,
    /// Claude Code's own `idle` / `busy`, for a session with an inbox.
    pub status: Option<String>,
    /// Where the session runs, relative to nothing (shown dimmed).
    pub cwd: Option<String>,
}

impl PickerSession {
    /// How a comment reaches it.
    fn transport(&self) -> &'static str {
        if self.session.address.is_some() {
            "inbox"
        } else if self.session.push {
            "push"
        } else {
            "next turn"
        }
    }
}

/// The modal session list.
#[derive(Debug, Clone)]
pub struct AgentPicker {
    /// The comment to send (the thread's latest) and its thread's root.
    pub comment_id: String,
    pub root_id: String,
    pub db_path: PathBuf,
    pub sessions: Vec<PickerSession>,
    selected: usize,
}

/// Every session a comment can go to now: the repo's Claude Code sessions,
/// mirrored into `agent_sessions` first, then any other live agent session.
pub(super) fn pickable_sessions(db: &Database) -> Vec<PickerSession> {
    let root = codemark_core::storage::Workspace::project_root(db);
    let found = claude_inbox::sessions_for_repo(claude_inbox::list_sessions(), &root);
    let rows = match claude_inbox::sync(db, &found) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(target: "codemark::agent", error = %e, "claude session sync failed");
            Vec::new()
        }
    };
    let mut out: Vec<PickerSession> = found
        .iter()
        .zip(rows)
        .map(|(c, session)| PickerSession {
            session,
            status: c.status.clone(),
            cwd: Some(c.cwd.to_string_lossy().into_owned()),
        })
        .collect();
    for s in db.list_agent_sessions(false).unwrap_or_default() {
        if s.is_live() && !out.iter().any(|p| p.session.id == s.id) {
            out.push(PickerSession { session: s, status: None, cwd: None });
        }
    }
    tracing::debug!(target: "codemark::agent", n = out.len(), "agent picker sessions");
    out
}

impl BrowserLayout {
    /// `a` in the code preview: send the thread under the cursor to an agent
    /// session. Returns `false` when the cursor is on no thread, so the key
    /// falls through.
    pub(super) fn open_agent_picker(&mut self) -> bool {
        self.flush_pending_step_preview();
        let Some(preview) = self.right_pane.steps.get_step_preview_mut() else { return false };
        let Some(root_id) = preview.focused_thread_id().map(str::to_string) else { return false };
        let db = self.workspace.db_for(self.right_pane.active_repo_root.as_deref());
        // The thread's latest comment by a person carries the question (an
        // agent's own answer is no question for an agent); the rest of the
        // thread rides along as context.
        // Agent-written comments are the recorded answers to deliveries, and
        // comments by the agent that owns the thread (the thread it started).
        // Matching every session label would skip a person who shares a name
        // with one.
        let answers = db.agent_answer_ids(&root_id).unwrap_or_default();
        let owner = db.agent_session_for_thread(&root_id).ok().flatten();
        let by_agent = |c: &codemark_core::engine::bookmark::BookmarkComment| {
            answers.contains(&c.id) || owner.as_ref().is_some_and(|o| o.display_name() == c.author)
        };
        let comment_id = db
            .get_comment(&root_id)
            .ok()
            .flatten()
            .and_then(|root| {
                let comments = db.list_comments_for_bookmark(&root.bookmark_id).ok()?;
                comments
                    .into_iter()
                    .filter(|c| c.id == root.id || c.parent_id.as_deref() == Some(&root.id))
                    .filter(|c| !by_agent(c))
                    .max_by(|a, b| a.created_at.cmp(&b.created_at))
                    .map(|c| c.id)
            })
            .unwrap_or_else(|| root_id.clone());
        let sessions = pickable_sessions(db);
        if sessions.is_empty() {
            self.notify(
                false,
                "No running agent session in this repo (start Claude Code here, or see `codemark agent sessions`)"
                    .into(),
            );
            return true;
        }
        tracing::debug!(target: "codemark::agent", thread = %root_id, comment = %comment_id, n = sessions.len(), "agent picker opened");
        self.agent_picker = Some(AgentPicker {
            comment_id,
            root_id,
            db_path: db.path().to_path_buf(),
            sessions,
            selected: 0,
        });
        true
    }

    pub(super) fn handle_agent_picker_key(&mut self, key: &KeyEvent) -> bool {
        let Some(picker) = self.agent_picker.as_mut() else { return false };
        let n = picker.sessions.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.agent_picker = None,
            KeyCode::Up | KeyCode::Char('k') => picker.selected = picker.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1).min(n.saturating_sub(1))
            }
            KeyCode::Enter => {
                if let Some(picker) = self.agent_picker.take() {
                    self.send_to_agent(picker);
                }
            }
            _ => {}
        }
        true
    }

    /// Queue the picked comment for the picked session and, for an inbox
    /// session, write it now.
    fn send_to_agent(&mut self, picker: AgentPicker) {
        let Some(target) = picker.sessions.get(picker.selected).cloned() else { return };
        let db = self.workspace.db_for(self.right_pane.active_repo_root.as_deref());
        if db.path() != picker.db_path {
            self.notify(false, "The repo changed while the picker was open; nothing sent".into());
            return;
        }
        let name = target.session.display_name().to_string();
        // One transaction: if the comment vanished meanwhile, the thread
        // isn't left bound to a session that got nothing.
        let queued = (|| -> codemark_core::error::Result<Delivery> {
            let tx = db.conn().unchecked_transaction()?;
            db.bind_agent_thread_if_unowned(&picker.root_id, &target.session.id)?;
            let d = Delivery::new(&picker.comment_id, &picker.root_id, &target.session.id);
            db.insert_delivery(&d)?;
            tx.commit()?;
            Ok(d)
        })();
        let delivery = match queued {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(target: "codemark::agent", error = %e, "could not queue comment for agent");
                self.notify(false, format!("Could not send to {name}: {e}"));
                return;
            }
        };
        tracing::info!(target: "codemark::agent", delivery = %delivery.id, session = %name, "comment sent to agent from TUI");
        // The thread's status row follows the delivery from here (sending,
        // answering, failed); the inbox write runs off the event loop.
        let message = if target.session.address.is_some() {
            run_inbox_in_background(db.path().to_path_buf());
            (true, format!("Sending to {name}"))
        } else if target.session.push {
            (true, format!("Sent to {name}"))
        } else {
            (true, format!("Queued for {name}'s next turn"))
        };
        self.right_pane.reload_step_comments(db);
        self.notify(message.0, message.1);
    }

    pub(super) fn agent_picker_bindings() -> [(&'static str, &'static str); 3] {
        [("↑/↓", "Select session"), ("Enter", "Send"), ("Esc", "Cancel")]
    }

    pub(super) fn render_agent_picker(&self, area: Rect, buf: &mut Buffer) {
        if let Some(picker) = &self.agent_picker {
            render(picker, area, buf);
        }
    }
}

fn render(picker: &AgentPicker, area: Rect, buf: &mut Buffer) {
    let palette = crate::theme::palette();
    let width = (area.width.saturating_mul(4) / 5).clamp(30.min(area.width), 80);
    let height = (picker.sessions.len() as u16 + 4).clamp(5.min(area.height), area.height.min(20));
    let popup = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    Widget::render(Clear, popup, buf);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(" Send comment to agent ")
        .title_style(Style::default().bold())
        .border_style(Style::default().fg(palette.accent));
    let inner = block.inner(popup);
    block.render(popup, buf);
    if inner.height < 2 {
        return;
    }
    let hint = "↑/↓ select · Enter send · Esc cancel";
    buf.set_line(
        inner.x,
        inner.y,
        &Line::from(Span::styled(hint, Style::default().fg(palette.dim))),
        inner.width,
    );
    let list = Rect { y: inner.y + 1, height: inner.height - 1, ..inner };
    let capacity = list.height as usize;
    let offset = (picker.selected + 1).saturating_sub(capacity);
    for (row, (i, s)) in picker.sessions.iter().enumerate().skip(offset).take(capacity).enumerate()
    {
        let selected = i == picker.selected;
        let mut spans = vec![
            Span::styled(if selected { "▸ " } else { "  " }, Style::default().fg(palette.accent)),
            Span::styled(
                format!("{:<20}", s.session.display_name()),
                if selected { Style::default().bold() } else { Style::default() },
            ),
            Span::styled(format!("{:<12}", s.session.kind), Style::default().fg(palette.dim)),
            Span::styled(format!("{:<10}", s.transport()), Style::default().fg(palette.accent)),
        ];
        if let Some(status) = &s.status {
            spans.push(Span::styled(format!("{status:<6}"), Style::default().fg(palette.dim)));
        }
        if let Some(cwd) = &s.cwd {
            spans.push(Span::styled(format!(" {cwd}"), Style::default().fg(palette.dim).italic()));
        }
        buf.set_line(list.x, list.y + row as u16, &Line::from(spans), list.width);
    }
}
