//! Storage for the live agent bridge (see [`crate::engine::agent`]).
//!
//! Status changes are compare-and-set (`UPDATE … WHERE status = <expected>`),
//! so two processes racing on one delivery can't both claim it.

use std::collections::HashMap;

use rusqlite::{OptionalExtension, Row, params};

use crate::engine::agent::{
    AgentSession, Delivery, DeliveryStatus, ThreadAgentState, answers_to, is_labelled,
    is_reachable, mentions, now_rfc3339,
};
use crate::engine::bookmark::BookmarkComment;
use crate::error::{Error, Result};
use crate::storage::db::Database;

/// Where [`Database::insert_comment_routed`] sent a comment.
#[derive(Debug, Clone, Default)]
pub struct Routed {
    /// The sessions it was queued for, matching `deliveries`.
    pub sessions: Vec<AgentSession>,
    pub deliveries: Vec<Delivery>,
    /// `@names` that matched no running agent session.
    pub unmatched: Vec<String>,
    /// `@names` that matched several running sessions, so went to none,
    /// with the names that tell them apart.
    pub ambiguous: Vec<(String, Vec<String>)>,
}

/// Who an `@name` refers to.
#[derive(Debug, Clone)]
pub enum MentionTarget {
    One(AgentSession),
    /// Several running sessions answer to it; none is picked.
    Ambiguous(Vec<AgentSession>),
    Unknown,
}

const SESSION_COLS: &str =
    "id, kind, label, external_ref, pid, started_at, heartbeat_at, ended_at, push, address";
const DELIVERY_COLS: &str = "id, comment_id, thread_id, session_id, status, created_at, \
     delivered_at, answered_at, answer_comment_id, error";

fn session_from_row(row: &Row<'_>) -> rusqlite::Result<AgentSession> {
    Ok(AgentSession {
        id: row.get(0)?,
        kind: row.get(1)?,
        label: row.get(2)?,
        external_ref: row.get(3)?,
        pid: row.get(4)?,
        started_at: row.get(5)?,
        heartbeat_at: row.get(6)?,
        ended_at: row.get(7)?,
        push: row.get(8)?,
        address: row.get(9)?,
    })
}

fn delivery_from_row(row: &Row<'_>) -> rusqlite::Result<Delivery> {
    let status: String = row.get(4)?;
    Ok(Delivery {
        id: row.get(0)?,
        comment_id: row.get(1)?,
        thread_id: row.get(2)?,
        session_id: row.get(3)?,
        // An unknown status (a newer writer) reads as failed rather than
        // breaking every query that touches the row.
        status: DeliveryStatus::parse(&status).unwrap_or(DeliveryStatus::Failed),
        created_at: row.get(5)?,
        delivered_at: row.get(6)?,
        answered_at: row.get(7)?,
        answer_comment_id: row.get(8)?,
        error: row.get(9)?,
    })
}

impl Database {
    // ── sessions ────────────────────────────────────────────────────────

    pub fn insert_agent_session(&self, s: &AgentSession) -> Result<()> {
        self.conn().execute(
            &format!(
                "INSERT INTO agent_sessions ({SESSION_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)"
            ),
            params![
                s.id,
                s.kind,
                s.label,
                s.external_ref,
                s.pid,
                s.started_at,
                s.heartbeat_at,
                s.ended_at,
                s.push,
                s.address
            ],
        )?;
        tracing::debug!(target: "codemark::agent", id = %s.id, kind = %s.kind, "session registered");
        Ok(())
    }

    /// Refresh a session's heartbeat. Errors if the session is gone.
    pub fn heartbeat_agent_session(&self, id: &str) -> Result<()> {
        let n = self.conn().execute(
            "UPDATE agent_sessions SET heartbeat_at = ?2 WHERE id = ?1",
            params![id, now_rfc3339()],
        )?;
        if n == 0 {
            return Err(Error::Input(format!("agent session {id} not found")));
        }
        Ok(())
    }

    /// Record where `id` can be messaged directly (`None` clears it), and
    /// refresh its label, pid and heartbeat: a Claude Code session seen in its
    /// registry is live by that sighting, with no adapter process beating.
    pub fn update_agent_session_address(
        &self,
        id: &str,
        address: Option<&str>,
        label: Option<&str>,
        pid: Option<i64>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE agent_sessions
                SET address = ?2,
                    label = COALESCE(?3, label),
                    pid = COALESCE(?4, pid),
                    heartbeat_at = ?5,
                    ended_at = NULL
              WHERE id = ?1",
            params![id, address, label, pid, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Record whether queued comments are pushed to `id` (`false`: it pulls
    /// them with `codemark_inbox`).
    pub fn set_agent_session_push(&self, id: &str, push: bool) -> Result<()> {
        self.conn()
            .execute("UPDATE agent_sessions SET push = ?2 WHERE id = ?1", params![id, push])?;
        Ok(())
    }

    /// The session of `s.kind` whose agent-side id is `s.external_ref`,
    /// inserting `s` when there is none. One statement, so two processes
    /// discovering the same agent session at once (the TUI reading Claude
    /// Code's registry, the session's own MCP server starting) share a row
    /// instead of each creating one. `s` without an `external_ref` is
    /// always inserted.
    pub fn get_or_insert_agent_session_by_external_ref(
        &self,
        s: &AgentSession,
    ) -> Result<AgentSession> {
        let Some(ext) = s.external_ref.as_deref() else {
            self.insert_agent_session(s)?;
            return Ok(s.clone());
        };
        let inserted = self.conn().execute(
            &format!(
                "INSERT INTO agent_sessions ({SESSION_COLS})
                 SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10
                  WHERE NOT EXISTS (
                        SELECT 1 FROM agent_sessions WHERE kind = ?2 AND external_ref = ?4)"
            ),
            params![
                s.id,
                s.kind,
                s.label,
                ext,
                s.pid,
                s.started_at,
                s.heartbeat_at,
                s.ended_at,
                s.push,
                s.address
            ],
        )?;
        if inserted > 0 {
            tracing::debug!(target: "codemark::agent", id = %s.id, kind = %s.kind, external_ref = ext, "session registered");
        }
        self.agent_session_by_external_ref(&s.kind, ext)?
            .ok_or_else(|| Error::Operation(format!("agent session {ext} vanished")))
    }

    /// The newest session of `kind` whose agent-side id is `external_ref`.
    pub fn agent_session_by_external_ref(
        &self,
        kind: &str,
        external_ref: &str,
    ) -> Result<Option<AgentSession>> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {SESSION_COLS} FROM agent_sessions
                      WHERE kind = ?1 AND external_ref = ?2
                      ORDER BY started_at DESC LIMIT 1"
                ),
                params![kind, external_ref],
                session_from_row,
            )
            .optional()?)
    }

    pub fn end_agent_session(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE agent_sessions SET ended_at = ?2 WHERE id = ?1 AND ended_at IS NULL",
            params![id, now_rfc3339()],
        )?;
        tracing::debug!(target: "codemark::agent", id, "session ended");
        Ok(())
    }

    /// End every session other than `id` registered at `address`: a socket
    /// serves one session, so whoever registers it last replaces the rest
    /// (an extension starting a new session in the same process reuses its
    /// socket path). Returns how many ended.
    pub fn end_other_sessions_at(&self, address: &str, id: &str) -> Result<usize> {
        let n = self.conn().execute(
            "UPDATE agent_sessions SET ended_at = ?3, address = NULL
              WHERE address = ?1 AND id != ?2 AND ended_at IS NULL",
            params![address, id, now_rfc3339()],
        )?;
        if n > 0 {
            tracing::debug!(target: "codemark::agent", address, replaced_by = id, n, "sessions on a reused socket ended");
        }
        Ok(n)
    }

    pub fn get_agent_session(&self, id: &str) -> Result<Option<AgentSession>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {SESSION_COLS} FROM agent_sessions WHERE id = ?1"),
                [id],
                session_from_row,
            )
            .optional()?)
    }

    /// Sessions, newest first. `include_ended` keeps cleanly ended ones.
    pub fn list_agent_sessions(&self, include_ended: bool) -> Result<Vec<AgentSession>> {
        let sql = format!(
            "SELECT {SESSION_COLS} FROM agent_sessions {} ORDER BY started_at DESC",
            if include_ended { "" } else { "WHERE ended_at IS NULL" }
        );
        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt.query_map([], session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ── threads ─────────────────────────────────────────────────────────

    /// Bind the thread rooted at `root_id` to `session_id`, replacing any
    /// earlier binding: replies to it now go to that session.
    pub fn bind_agent_thread(&self, root_id: &str, session_id: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO agent_threads (comment_id, session_id, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(comment_id) DO UPDATE SET session_id = excluded.session_id",
            params![root_id, session_id, now_rfc3339()],
        )?;
        tracing::debug!(target: "codemark::agent", thread = root_id, session = session_id, "thread bound");
        Ok(())
    }

    /// Give the thread rooted at `root_id` to `session_id` unless an agent
    /// already owns it. One statement, so two concurrent sends can't both
    /// see it unowned and overwrite each other. Returns whether it bound.
    pub fn bind_agent_thread_if_unowned(&self, root_id: &str, session_id: &str) -> Result<bool> {
        let n = self.conn().execute(
            "INSERT INTO agent_threads (comment_id, session_id, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(comment_id) DO NOTHING",
            params![root_id, session_id, now_rfc3339()],
        )?;
        if n > 0 {
            tracing::debug!(target: "codemark::agent", thread = root_id, session = session_id, "thread bound");
        }
        Ok(n > 0)
    }

    /// Ids of the comments in the thread rooted at `root_id` that were an
    /// agent's answer to a delivery.
    pub fn agent_answer_ids(&self, root_id: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn().prepare(
            "SELECT DISTINCT answer_comment_id FROM agent_deliveries
              WHERE thread_id = ?1 AND answer_comment_id IS NOT NULL",
        )?;
        let ids = stmt
            .query_map(params![root_id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids)
    }

    /// Hand `heir` what the agent's earlier sessions left behind: an agent
    /// that restarted under a new row (same kind and name, no agent-side id
    /// to resume under, the old row ended) takes over the threads those rows
    /// owned and the comments still queued for them, so what was sent while
    /// it was down reaches it. Returns the deliveries moved.
    pub fn take_over_ended_sessions(&self, heir: &AgentSession) -> Result<usize> {
        let predecessors = "SELECT id FROM agent_sessions
             WHERE ended_at IS NOT NULL AND external_ref IS NULL
               AND kind = ?2 AND COALESCE(label, kind) = ?3 AND id != ?1";
        let tx = self.conn().unchecked_transaction()?;
        let args = params![heir.id, heir.kind, heir.display_name()];
        let threads = self.conn().execute(
            &format!(
                "UPDATE agent_threads SET session_id = ?1 WHERE session_id IN ({predecessors})"
            ),
            args,
        )?;
        let moved = self.conn().execute(
            &format!(
                "UPDATE agent_deliveries SET session_id = ?1
                  WHERE status = 'queued' AND session_id IN ({predecessors})"
            ),
            args,
        )?;
        tx.commit()?;
        if threads + moved > 0 {
            tracing::debug!(target: "codemark::agent", heir = %heir.id, threads, deliveries = moved, "agent's new session took over");
        }
        Ok(moved)
    }

    /// The session that owns the thread rooted at `root_id`, if any.
    pub fn agent_session_for_thread(&self, root_id: &str) -> Result<Option<AgentSession>> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {} FROM agent_threads t JOIN agent_sessions s ON s.id = t.session_id
                     WHERE t.comment_id = ?1",
                    SESSION_COLS
                        .split(", ")
                        .map(|c| format!("s.{c}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                [root_id],
                session_from_row,
            )
            .optional()?)
    }

    /// Agent state for each bound thread among `root_ids`: its session and
    /// newest delivery. Threads with no binding are absent from the map.
    pub fn agent_thread_states(
        &self,
        root_ids: &[&str],
    ) -> Result<HashMap<String, ThreadAgentState>> {
        let mut out = HashMap::new();
        for root in root_ids {
            let Some(session) = self.agent_session_for_thread(root)? else { continue };
            let latest = self
                .conn()
                .query_row(
                    &format!(
                        "SELECT {DELIVERY_COLS} FROM agent_deliveries WHERE thread_id = ?1
                         ORDER BY created_at DESC, rowid DESC LIMIT 1"
                    ),
                    [root],
                    delivery_from_row,
                )
                .optional()?;
            // A one-off @mention waits on the mentioned agent, not the owner.
            let session = match &latest {
                Some(d) if d.session_id != session.id => {
                    self.get_agent_session(&d.session_id)?.unwrap_or(session)
                }
                _ => session,
            };
            out.insert(root.to_string(), ThreadAgentState { session, latest });
        }
        Ok(out)
    }

    // ── deliveries ──────────────────────────────────────────────────────

    /// The session `@name` refers to, when exactly one does (see
    /// [`Self::resolve_mention`]).
    pub fn mentioned_session(&self, name: &str) -> Result<Option<AgentSession>> {
        Ok(match self.resolve_mention(name)? {
            MentionTarget::One(s) => Some(s),
            _ => None,
        })
    }

    /// Who `@name` refers to, among sessions not ended that something can
    /// reach ([`is_reachable`]):
    ///
    /// - sessions labelled `name` first, else sessions of that kind
    ///   (`@claude` is any Claude Code session);
    /// - among those, the live ones; one is the answer, several are
    ///   ambiguous, and codemark won't guess between them;
    /// - none live: the freshest offline one, which gets it when it is back.
    pub fn resolve_mention(&self, name: &str) -> Result<MentionTarget> {
        let candidates: Vec<AgentSession> = self
            .list_agent_sessions(false)?
            .into_iter()
            .filter(|s| answers_to(s, name) && is_reachable(s))
            .collect();
        let labelled = |s: &AgentSession| is_labelled(s, name);
        let pool: Vec<AgentSession> = if candidates.iter().any(labelled) {
            candidates.into_iter().filter(labelled).collect()
        } else {
            candidates
        };
        let (mut live, offline): (Vec<_>, Vec<_>) = pool.into_iter().partition(|s| s.is_live());
        Ok(match live.len() {
            1 => MentionTarget::One(live.remove(0)),
            0 => offline
                .into_iter()
                .max_by(|a, b| a.heartbeat_at.cmp(&b.heartbeat_at))
                .map_or(MentionTarget::Unknown, MentionTarget::One),
            _ => MentionTarget::Ambiguous(live),
        })
    }

    /// Insert a person's comment in the thread rooted at `root_id` (the
    /// comment itself for a new thread) and queue it for the agents it
    /// concerns, in one transaction:
    ///
    /// - each `@name` in the body goes to that agent's session. A thread no
    ///   agent owns becomes the first mentioned agent's; on an owned thread
    ///   a mention is a one-off delivery and ownership stays put;
    /// - a reply that addresses no agent goes to the session that owns the
    ///   thread. One that does (a mention resolved, or one that named several
    ///   sessions) is for them, not the owner;
    /// - an `@name` several running sessions answer to goes to none of them
    ///   ([`Routed::ambiguous`]).
    pub fn insert_comment_routed(
        &self,
        comment: &BookmarkComment,
        root_id: &str,
    ) -> Result<Routed> {
        let tx = self.conn().unchecked_transaction()?;
        self.insert_comment(comment)?;
        let mut owner = self.agent_session_for_thread(root_id)?;
        // An owner that ended for good (no agent-side id to come back under,
        // as a resumed Claude Code session does) hands the thread to the live
        // session going by its name: the agent restarted, under a new row.
        if let Some(o) = &owner
            && o.ended_at.is_some()
            && o.external_ref.is_none()
            && let Some(heir) = self.mentioned_session(o.display_name())?.filter(|s| {
                s.id != o.id
                    && s.kind == o.kind
                    && s.display_name().eq_ignore_ascii_case(o.display_name())
                    && s.is_live()
            })
        {
            tracing::debug!(target: "codemark::agent", thread = root_id, from = %o.id, to = %heir.id, "thread handed to the agent's new session");
            self.bind_agent_thread(root_id, &heir.id)?;
            owner = Some(heir);
        }
        let mut targets: Vec<AgentSession> = Vec::new();
        let mut unmatched = Vec::new();
        let mut ambiguous = Vec::new();
        for name in mentions(&comment.body) {
            let session = match self.resolve_mention(&name)? {
                MentionTarget::One(s) => s,
                MentionTarget::Ambiguous(all) => {
                    let names = all.iter().map(|s| s.display_name().to_string()).collect();
                    ambiguous.push((name, names));
                    continue;
                }
                MentionTarget::Unknown => {
                    unmatched.push(name);
                    continue;
                }
            };
            if owner.is_none() {
                self.bind_agent_thread(root_id, &session.id)?;
                owner = Some(session.clone());
            }
            if !targets.iter().any(|t| t.id == session.id) {
                targets.push(session);
            }
        }
        // A reply addressed to no agent is for the thread's owner.
        let addressed = !targets.is_empty() || !ambiguous.is_empty();
        if comment.id != root_id
            && !addressed
            && let Some(o) = &owner
        {
            targets.push(o.clone());
        }
        let mut deliveries = Vec::with_capacity(targets.len());
        for t in &targets {
            let d = Delivery::new(&comment.id, root_id, &t.id);
            self.insert_delivery(&d)?;
            deliveries.push(d);
        }
        tx.commit()?;
        for d in &deliveries {
            tracing::debug!(target: "codemark::agent", delivery = %d.id, session = %d.session_id, thread = root_id, "comment queued for agent");
        }
        if !unmatched.is_empty() || !ambiguous.is_empty() {
            tracing::debug!(target: "codemark::agent", ?unmatched, ?ambiguous, "mentions that reached no agent");
        }
        Ok(Routed { sessions: targets, deliveries, unmatched, ambiguous })
    }

    /// Insert a user's reply, routed as [`Self::insert_comment_routed`].
    /// Returns the first delivery (the owner's, when the thread has one).
    pub fn insert_reply_with_delivery(
        &self,
        reply: &BookmarkComment,
        root_id: &str,
    ) -> Result<Option<Delivery>> {
        Ok(self.insert_comment_routed(reply, root_id)?.deliveries.into_iter().next())
    }

    pub fn insert_delivery(&self, d: &Delivery) -> Result<()> {
        self.conn().execute(
            &format!(
                "INSERT INTO agent_deliveries ({DELIVERY_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)"
            ),
            params![
                d.id,
                d.comment_id,
                d.thread_id,
                d.session_id,
                d.status.as_str(),
                d.created_at,
                d.delivered_at,
                d.answered_at,
                d.answer_comment_id,
                d.error
            ],
        )?;
        Ok(())
    }

    pub fn get_delivery(&self, id: &str) -> Result<Option<Delivery>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {DELIVERY_COLS} FROM agent_deliveries WHERE id = ?1"),
                [id],
                delivery_from_row,
            )
            .optional()?)
    }

    /// Deliveries for `session_id` in `status`, oldest first.
    pub fn deliveries_for_session(
        &self,
        session_id: &str,
        status: DeliveryStatus,
    ) -> Result<Vec<Delivery>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {DELIVERY_COLS} FROM agent_deliveries
             WHERE session_id = ?1 AND status = ?2 ORDER BY created_at ASC"
        ))?;
        let rows = stmt.query_map(params![session_id, status.as_str()], delivery_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Claim a queued delivery for `session_id` (queued → delivered). Returns
    /// `false` when it is no longer queued for that session: another process
    /// claimed it, or a restarted agent's new session took it over after the
    /// caller read it (an envelope naming the old session couldn't close it).
    pub fn claim_delivery(&self, id: &str, session_id: &str) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE agent_deliveries SET status = 'delivered', delivered_at = ?3
              WHERE id = ?1 AND session_id = ?2 AND status = 'queued'",
            params![id, session_id, now_rfc3339()],
        )?;
        tracing::debug!(target: "codemark::agent", delivery = id, session = session_id, claimed = n > 0, "delivery claim");
        Ok(n > 0)
    }

    /// Move a delivery from `from` to `to`, stamping the matching time.
    /// Returns `false` when it was no longer in `from` (someone else moved it).
    pub fn transition_delivery(
        &self,
        id: &str,
        from: DeliveryStatus,
        to: DeliveryStatus,
        error: Option<&str>,
    ) -> Result<bool> {
        let stamp = match to {
            DeliveryStatus::Delivered => "delivered_at",
            DeliveryStatus::Answered => "answered_at",
            _ => "created_at", // rewritten to itself below
        };
        let sql = if stamp == "created_at" {
            "UPDATE agent_deliveries SET status = ?3, error = COALESCE(?5, error)
             WHERE id = ?1 AND status = ?2"
                .to_string()
        } else {
            format!(
                "UPDATE agent_deliveries SET status = ?3, {stamp} = ?4, error = COALESCE(?5, error)
                 WHERE id = ?1 AND status = ?2"
            )
        };
        let n = self
            .conn()
            .execute(&sql, params![id, from.as_str(), to.as_str(), now_rfc3339(), error])?;
        tracing::debug!(target: "codemark::agent", delivery = id, from = from.as_str(), to = to.as_str(), moved = n > 0, "delivery transition");
        Ok(n > 0)
    }

    /// Insert an agent's answer to a thread and mark the deliveries that
    /// session received there (`delivered`) answered, in one transaction.
    /// Ones still `queued` were never read: a question the user added while
    /// the agent wrote this answer stays open for it. Returns how many
    /// deliveries it closed.
    pub fn insert_agent_answer(
        &self,
        answer: &BookmarkComment,
        root_id: &str,
        session_id: &str,
        up_to: Option<&str>,
    ) -> Result<usize> {
        let tx = self.conn().unchecked_transaction()?;
        self.insert_comment(answer)?;
        // With `up_to` (the delivery the agent is answering), close it and
        // the ones it received before it; a later push, even one already
        // written to its inbox, is a question it hasn't read.
        let n = self.conn().execute(
            "UPDATE agent_deliveries
             SET status = 'answered', answered_at = ?3, answer_comment_id = ?4
             WHERE thread_id = ?1 AND session_id = ?2
               AND (
                    (?5 IS NULL AND status = 'delivered')
                 OR (id = ?5 AND status IN ('queued', 'delivered'))
                 OR (status = 'delivered'
                     AND created_at <= (SELECT created_at FROM agent_deliveries WHERE id = ?5))
               )",
            params![root_id, session_id, now_rfc3339(), answer.id, up_to],
        )?;
        tx.commit()?;
        tracing::debug!(target: "codemark::agent", thread = root_id, session = session_id, ?up_to, closed = n, "agent answered");
        Ok(n)
    }

    /// Cancel the open deliveries on a thread (the user gave up waiting).
    pub fn cancel_thread_deliveries(&self, root_id: &str) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE agent_deliveries SET status = 'cancelled'
             WHERE thread_id = ?1 AND status IN ('queued', 'delivered')",
            [root_id],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::bookmark::{Bookmark, BookmarkHealth};

    fn bookmark(db: &Database) -> Bookmark {
        let bm = Bookmark {
            id: "bm-1".into(),
            query: "(function_item) @target".into(),
            language: "rust".into(),
            grammar_source: None,
            forked_from: None,
            branch: None,
            file_path: "src/lib.rs".into(),
            content_hash: None,
            commit_hash: None,
            health: BookmarkHealth::Active,
            resolution_method: None,
            last_resolved_at: None,
            stale_since: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            created_by: None,
            current_resolution_id: None,
            repo_id: None,
            tags: Vec::new(),
            annotations: Vec::new(),
            comments: vec![],
        };
        db.insert_bookmark(&bm).unwrap();
        bm
    }

    #[test]
    fn push_round_trips_through_the_database() {
        let db = Database::open_in_memory().unwrap();
        let pull = AgentSession::new("codex", None).with_push(false);
        let push = AgentSession::new("claude-code", None);
        db.insert_agent_session(&pull).unwrap();
        db.insert_agent_session(&push).unwrap();
        assert!(!db.get_agent_session(&pull.id).unwrap().unwrap().push);
        assert!(db.get_agent_session(&push.id).unwrap().unwrap().push);
    }

    #[test]
    fn a_session_without_a_socket_is_saved_as_pulling() {
        let db = Database::open_in_memory().unwrap();
        let s = AgentSession::new("claude-code", None);
        db.insert_agent_session(&s).unwrap();
        db.set_agent_session_push(&s.id, false).unwrap();
        assert!(!db.get_agent_session(&s.id).unwrap().unwrap().push);
    }

    #[test]
    fn reply_on_bound_thread_queues_and_answer_closes_it() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let session = AgentSession::new("claude-code", Some("claude".into()));
        db.insert_agent_session(&session).unwrap();

        let root = BookmarkComment::new(&bm.id, "claude", "This arm swallows EOF");
        db.insert_comment(&root).unwrap();
        db.bind_agent_thread(&root.id, &session.id).unwrap();

        let reply = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&bm.id, "daniel", "why not in the lexer?")
        };
        let d = db.insert_reply_with_delivery(&reply, &root.id).unwrap().expect("queued");
        assert_eq!(d.status, DeliveryStatus::Queued);
        assert_eq!(
            db.deliveries_for_session(&session.id, DeliveryStatus::Queued).unwrap().len(),
            1
        );

        // Only one claimer wins.
        assert!(
            db.transition_delivery(&d.id, DeliveryStatus::Queued, DeliveryStatus::Delivered, None)
                .unwrap()
        );
        assert!(
            !db.transition_delivery(&d.id, DeliveryStatus::Queued, DeliveryStatus::Delivered, None)
                .unwrap()
        );

        let answer = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&bm.id, "claude", "the lexer can't see the parser state")
        };
        assert_eq!(db.insert_agent_answer(&answer, &root.id, &session.id, None).unwrap(), 1);
        let d = db.get_delivery(&d.id).unwrap().unwrap();
        assert_eq!(d.status, DeliveryStatus::Answered);
        assert_eq!(d.answer_comment_id.as_deref(), Some(answer.id.as_str()));

        let states = db.agent_thread_states(&[root.id.as_str()]).unwrap();
        assert_eq!(states[&root.id].latest.as_ref().unwrap().status, DeliveryStatus::Answered);
    }

    #[test]
    fn get_or_insert_by_external_ref_shares_one_row() {
        let db = Database::open_in_memory().unwrap();
        let mut a = AgentSession::new("claude-code", Some("codemark-47".into()));
        a.external_ref = Some("1d5e7baf".into());
        let mut b = AgentSession::new("claude-code", Some("claude".into()));
        b.external_ref = Some("1d5e7baf".into());
        let first = db.get_or_insert_agent_session_by_external_ref(&a).unwrap();
        let second = db.get_or_insert_agent_session_by_external_ref(&b).unwrap();
        assert_eq!(first.id, a.id);
        assert_eq!(second.id, a.id, "the second discoverer reuses the row");
        assert_eq!(db.list_agent_sessions(true).unwrap().len(), 1);
    }

    #[test]
    fn an_answer_leaves_a_question_it_never_read_open() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let session = AgentSession::new("claude-code", Some("claude".into()));
        db.insert_agent_session(&session).unwrap();
        let root = BookmarkComment::new(&bm.id, "claude", "This arm swallows EOF");
        db.insert_comment(&root).unwrap();
        db.bind_agent_thread(&root.id, &session.id).unwrap();

        let read = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&bm.id, "daniel", "why?")
        };
        let read = db.insert_reply_with_delivery(&read, &root.id).unwrap().unwrap();
        db.transition_delivery(&read.id, DeliveryStatus::Queued, DeliveryStatus::Delivered, None)
            .unwrap();
        // Added while the agent was answering the first one.
        let unread = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&bm.id, "daniel", "and what about CRLF?")
        };
        let unread = db.insert_reply_with_delivery(&unread, &root.id).unwrap().unwrap();

        let answer = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&bm.id, "claude", "EOF is a token")
        };
        assert_eq!(db.insert_agent_answer(&answer, &root.id, &session.id, None).unwrap(), 1);
        assert_eq!(db.get_delivery(&read.id).unwrap().unwrap().status, DeliveryStatus::Answered);
        assert_eq!(db.get_delivery(&unread.id).unwrap().unwrap().status, DeliveryStatus::Queued);
    }

    #[test]
    fn an_answer_up_to_a_delivery_leaves_later_pushes_open() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let session = AgentSession::new("claude-code", Some("claude".into()));
        db.insert_agent_session(&session).unwrap();
        let root = BookmarkComment::new(&bm.id, "claude", "This arm swallows EOF");
        db.insert_comment(&root).unwrap();
        db.bind_agent_thread(&root.id, &session.id).unwrap();
        let mut ids = Vec::new();
        for body in ["first?", "second?"] {
            let c = BookmarkComment {
                parent_id: Some(root.id.clone()),
                ..BookmarkComment::new(&bm.id, "daniel", body)
            };
            let d = db.insert_reply_with_delivery(&c, &root.id).unwrap().unwrap();
            // Both pushed: the second while the agent was answering the first.
            db.transition_delivery(&d.id, DeliveryStatus::Queued, DeliveryStatus::Delivered, None)
                .unwrap();
            ids.push(d.id);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let answer = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&bm.id, "claude", "answer to the first")
        };
        assert_eq!(
            db.insert_agent_answer(&answer, &root.id, &session.id, Some(&ids[0])).unwrap(),
            1
        );
        assert_eq!(db.get_delivery(&ids[0]).unwrap().unwrap().status, DeliveryStatus::Answered);
        assert_eq!(db.get_delivery(&ids[1]).unwrap().unwrap().status, DeliveryStatus::Delivered);
    }

    #[test]
    fn reply_on_unbound_thread_has_no_delivery() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let root = BookmarkComment::new(&bm.id, "daniel", "note to self");
        db.insert_comment(&root).unwrap();
        let reply = BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&bm.id, "daniel", "still true")
        };
        assert!(db.insert_reply_with_delivery(&reply, &root.id).unwrap().is_none());
        assert!(db.agent_thread_states(&[root.id.as_str()]).unwrap().is_empty());
    }

    /// A pushed session with an address (so mentions can reach it).
    fn reachable(kind: &str, label: &str) -> AgentSession {
        let s = AgentSession::new(kind, Some(label.into()));
        AgentSession { address: Some(format!("/tmp/{}.sock", s.id)), ..s }
    }

    fn session(db: &Database, kind: &str, label: &str) -> AgentSession {
        let s = reachable(kind, label);
        db.insert_agent_session(&s).unwrap();
        s
    }

    fn reply_to(root: &BookmarkComment, body: &str) -> BookmarkComment {
        BookmarkComment {
            parent_id: Some(root.id.clone()),
            ..BookmarkComment::new(&root.bookmark_id, "daniel", body)
        }
    }

    #[test]
    fn a_mention_in_a_new_thread_gives_it_to_that_agent() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let claude = session(&db, "claude-code", "claude");
        session(&db, "codex", "codex");

        let root = BookmarkComment::new(&bm.id, "daniel", "@claude does this follow a convention?");
        let routed = db.insert_comment_routed(&root, &root.id).unwrap();
        assert_eq!(routed.deliveries.len(), 1);
        assert_eq!(routed.deliveries[0].session_id, claude.id);
        assert_eq!(routed.deliveries[0].comment_id, root.id);
        assert!(routed.unmatched.is_empty());
        assert_eq!(db.agent_session_for_thread(&root.id).unwrap().unwrap().id, claude.id);

        // Later replies need no mention: the thread is claude's now.
        let d = db.insert_reply_with_delivery(&reply_to(&root, "and why?"), &root.id).unwrap();
        assert_eq!(d.unwrap().session_id, claude.id);
    }

    #[test]
    fn a_label_with_spaces_is_reached_by_its_kebab_case_mention() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let review = session(&db, "claude-code", "Review Agent");
        session(&db, "claude-code", "review");

        let root = BookmarkComment::new(&bm.id, "daniel", "@review-agent is this safe?");
        let routed = db.insert_comment_routed(&root, &root.id).unwrap();
        assert!(routed.unmatched.is_empty());
        assert_eq!(routed.deliveries.len(), 1);
        assert_eq!(routed.deliveries[0].session_id, review.id);
    }

    #[test]
    fn a_mention_on_an_owned_thread_is_one_off_and_keeps_the_owner() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let claude = session(&db, "claude-code", "claude");
        let codex = session(&db, "codex", "codex");
        let root = BookmarkComment::new(&bm.id, "claude", "This arm swallows EOF");
        db.insert_comment(&root).unwrap();
        db.bind_agent_thread(&root.id, &claude.id).unwrap();

        let routed =
            db.insert_comment_routed(&reply_to(&root, "@codex do you agree?"), &root.id).unwrap();
        let to: Vec<&str> = routed.deliveries.iter().map(|d| d.session_id.as_str()).collect();
        assert_eq!(to, [codex.id.as_str()], "addressed to codex, not the owner");
        assert_eq!(db.agent_session_for_thread(&root.id).unwrap().unwrap().id, claude.id);
        // The status row names the agent the newest delivery waits on.
        let state = &db.agent_thread_states(&[root.id.as_str()]).unwrap()[&root.id];
        assert_eq!(state.session.id, codex.id);
    }

    #[test]
    fn an_ended_agent_hands_its_thread_only_to_a_session_of_its_name() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let old = session(&db, "pi", "pi");
        let root = BookmarkComment::new(&bm.id, "daniel", "@pi is this safe?");
        db.insert_comment_routed(&root, &root.id).unwrap();
        db.end_agent_session(&old.id).unwrap();
        session(&db, "pi", "reviewer");

        let routed = db.insert_comment_routed(&reply_to(&root, "and now?"), &root.id).unwrap();
        assert_eq!(routed.deliveries[0].session_id, old.id, "waits for pi, not reviewer");
        assert_eq!(db.agent_session_for_thread(&root.id).unwrap().unwrap().id, old.id);
    }

    #[test]
    fn a_claim_read_before_a_takeover_fails() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let old = session(&db, "pi", "pi");
        let root = BookmarkComment::new(&bm.id, "daniel", "@pi is this safe?");
        let d = db.insert_comment_routed(&root, &root.id).unwrap().deliveries.remove(0);
        db.end_agent_session(&old.id).unwrap();
        let new = session(&db, "pi", "pi");
        db.take_over_ended_sessions(&new).unwrap();

        assert!(!db.claim_delivery(&d.id, &old.id).unwrap(), "stale claim");
        assert!(db.claim_delivery(&d.id, &new.id).unwrap());
        assert!(!db.claim_delivery(&d.id, &new.id).unwrap(), "claimed once");
    }

    #[test]
    fn a_reply_to_an_ended_agent_goes_to_its_new_session() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let old = session(&db, "pi", "pi");
        let root = BookmarkComment::new(&bm.id, "daniel", "@pi is this safe?");
        db.insert_comment_routed(&root, &root.id).unwrap();
        db.end_agent_session(&old.id).unwrap();
        let new = session(&db, "pi", "pi");

        let routed = db.insert_comment_routed(&reply_to(&root, "and now?"), &root.id).unwrap();
        let to: Vec<&str> = routed.deliveries.iter().map(|d| d.session_id.as_str()).collect();
        assert_eq!(to, [new.id.as_str()]);
        assert_eq!(db.agent_session_for_thread(&root.id).unwrap().unwrap().id, new.id);
    }

    #[test]
    fn a_restarted_agent_gets_what_was_sent_while_it_was_down() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let old = session(&db, "pi", "pi");
        let root = BookmarkComment::new(&bm.id, "daniel", "@pi is this safe?");
        db.insert_comment_routed(&root, &root.id).unwrap();
        db.end_agent_session(&old.id).unwrap();
        // Sent while pi is down: it waits on the old row.
        let waiting = db.insert_comment_routed(&reply_to(&root, "and now?"), &root.id).unwrap();
        assert_eq!(waiting.deliveries[0].session_id, old.id);
        let other = session(&db, "pi", "reviewer");

        let new = session(&db, "pi", "pi");
        assert_eq!(db.take_over_ended_sessions(&new).unwrap(), 2);
        let queued = db.deliveries_for_session(&new.id, DeliveryStatus::Queued).unwrap();
        assert!(queued.iter().any(|d| d.id == waiting.deliveries[0].id));
        assert_eq!(db.agent_session_for_thread(&root.id).unwrap().unwrap().id, new.id);
        assert_eq!(db.take_over_ended_sessions(&other).unwrap(), 0, "another name");
    }

    #[test]
    fn registering_a_socket_again_replaces_its_old_session() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let old = session(&db, "pi", "pi");
        let addr = old.address.clone().unwrap();
        let root = BookmarkComment::new(&bm.id, "daniel", "@pi is this safe?");
        db.insert_comment_routed(&root, &root.id).unwrap();
        let mut new = reachable("pi", "pi");
        new.address = Some(addr.clone());
        db.insert_agent_session(&new).unwrap();

        assert_eq!(db.end_other_sessions_at(&addr, &new.id).unwrap(), 1);
        db.take_over_ended_sessions(&new).unwrap();
        assert!(
            matches!(db.resolve_mention("pi").unwrap(), MentionTarget::One(s) if s.id == new.id)
        );
        assert_eq!(db.agent_session_for_thread(&root.id).unwrap().unwrap().id, new.id);
    }

    #[test]
    fn a_reply_to_an_ended_claude_session_waits_for_it() {
        // A resumed Claude Code session comes back under its own row.
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let mut old = reachable("claude-code", "claude");
        old.external_ref = Some("cc-1".into());
        db.insert_agent_session(&old).unwrap();
        let root = BookmarkComment::new(&bm.id, "daniel", "@claude is this safe?");
        db.insert_comment_routed(&root, &root.id).unwrap();
        db.end_agent_session(&old.id).unwrap();
        session(&db, "claude-code", "claude");

        let routed = db.insert_comment_routed(&reply_to(&root, "and now?"), &root.id).unwrap();
        assert_eq!(routed.deliveries[0].session_id, old.id);
    }

    #[test]
    fn unknown_and_ended_agents_are_unmatched() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let gone = session(&db, "codex", "codex");
        db.end_agent_session(&gone.id).unwrap();
        let root = BookmarkComment::new(&bm.id, "daniel", "@codex @gemini anyone?");
        let routed = db.insert_comment_routed(&root, &root.id).unwrap();
        assert!(routed.deliveries.is_empty());
        assert_eq!(routed.unmatched, ["codex", "gemini"]);
        assert!(db.agent_session_for_thread(&root.id).unwrap().is_none());
    }

    #[test]
    fn a_mention_prefers_the_live_session() {
        let db = Database::open_in_memory().unwrap();
        let stale = AgentSession {
            heartbeat_at: "2026-01-01T00:00:00.000Z".into(),
            ..reachable("claude-code", "claude")
        };
        db.insert_agent_session(&stale).unwrap();
        let live = session(&db, "claude-code", "claude");
        assert_eq!(db.mentioned_session("claude").unwrap().unwrap().id, live.id);
        assert_eq!(db.mentioned_session("CLAUDE-code").unwrap().unwrap().id, live.id);
        assert!(db.mentioned_session("codex").unwrap().is_none());
    }

    #[test]
    fn a_mention_in_a_reply_goes_to_that_agent_not_the_owner() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let opencode = session(&db, "opencode", "opencode");
        let claude = session(&db, "claude-code", "agent-messaging");
        let root = BookmarkComment::new(&bm.id, "daniel", "@opencode is this safe?");
        db.insert_comment_routed(&root, &root.id).unwrap();

        let routed =
            db.insert_comment_routed(&reply_to(&root, "@claude any thoughts?"), &root.id).unwrap();
        let to: Vec<&str> = routed.deliveries.iter().map(|d| d.session_id.as_str()).collect();
        assert_eq!(to, [claude.id.as_str()], "@claude names the Claude Code session by kind");
        // The owner keeps the thread, and gets the next unaddressed reply.
        assert_eq!(db.agent_session_for_thread(&root.id).unwrap().unwrap().id, opencode.id);
        let routed = db.insert_comment_routed(&reply_to(&root, "thanks"), &root.id).unwrap();
        assert_eq!(routed.deliveries[0].session_id, opencode.id);
    }

    #[test]
    fn a_mention_several_sessions_answer_to_goes_to_none() {
        let db = Database::open_in_memory().unwrap();
        let bm = bookmark(&db);
        let opencode = session(&db, "opencode", "opencode");
        session(&db, "claude-code", "agent-messaging");
        session(&db, "claude-code", "tagging-improvements");
        let root = BookmarkComment::new(&bm.id, "daniel", "@opencode is this safe?");
        db.insert_comment_routed(&root, &root.id).unwrap();

        let routed =
            db.insert_comment_routed(&reply_to(&root, "@claude any thoughts?"), &root.id).unwrap();
        assert!(routed.deliveries.is_empty(), "neither Claude, nor the owner");
        assert_eq!(routed.ambiguous.len(), 1);
        let (name, mut names) = routed.ambiguous[0].clone();
        names.sort();
        assert_eq!(
            (name.as_str(), names),
            ("claude", vec!["agent-messaging".to_string(), "tagging-improvements".to_string()])
        );
        // The session's own name tells them apart.
        let routed = db
            .insert_comment_routed(&reply_to(&root, "@tagging-improvements then?"), &root.id)
            .unwrap();
        assert_eq!(routed.sessions[0].display_name(), "tagging-improvements");
        assert_eq!(db.agent_session_for_thread(&root.id).unwrap().unwrap().id, opencode.id);
    }

    #[test]
    fn a_session_nothing_can_reach_is_not_mentioned() {
        let db = Database::open_in_memory().unwrap();
        // A leftover pushed session with no address (an old adapter).
        db.insert_agent_session(&AgentSession::new("claude-code", Some("claude".into()))).unwrap();
        let inbox = session(&db, "claude-code", "agent-messaging");
        assert_eq!(db.mentioned_session("claude").unwrap().unwrap().id, inbox.id);
        // A pull session is reachable without an address.
        let codex = AgentSession::new("codex", None).with_push(false);
        db.insert_agent_session(&codex).unwrap();
        assert_eq!(db.mentioned_session("codex").unwrap().unwrap().id, codex.id);
    }
}
