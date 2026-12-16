//! Live agent bridge: sessions, the threads they own, and deliveries.
//!
//! The database is the bus. An adapter process registers an
//! [`AgentSession`] for a running agent (Claude Code, pi, Codex...). Threads
//! the agent starts are bound to that session. When a user replies to a bound
//! thread, the reply is written together with a [`Delivery`] row; the
//! session's adapter picks it up, pushes it into the agent, and the agent's
//! answer lands back in the thread. The TUI watches the same rows to show a
//! pending indicator and the answer, live.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A session counts as live while its heartbeat is younger than this.
pub const SESSION_LIVE_SECS: i64 = 15;

/// A delivered reply with no answer after this long is shown as expired.
pub const DELIVERY_EXPIRY_SECS: i64 = 5 * 60;

/// Timestamp format used for every bridge row.
pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Seconds between `iso` and now; `None` when `iso` does not parse.
pub fn age_secs(iso: &str) -> Option<i64> {
    let at = DateTime::parse_from_rfc3339(iso).ok()?;
    Some((Utc::now() - at.with_timezone(&Utc)).num_seconds())
}

/// A running (or past) agent session that can take pushed replies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSession {
    pub id: String,
    /// `claude-code`, `codex`, `pi`, `pull`...
    pub kind: String,
    /// Short name shown in the TUI (`claude`); falls back to `kind`.
    pub label: Option<String>,
    /// The agent's own session or thread id, for resuming it later.
    pub external_ref: Option<String>,
    pub pid: Option<i64>,
    pub started_at: String,
    pub heartbeat_at: String,
    pub ended_at: Option<String>,
    /// Whether replies are pushed to the agent (a channel, an extension).
    /// `false` for agents that fetch them on their next turn, such as a
    /// plain MCP client calling `codemark_inbox`.
    #[serde(default = "default_push")]
    pub push: bool,
    /// Where the session can be messaged directly: for Claude Code, its
    /// cross-session inbox socket. A session with an address gets replies
    /// written to that socket by whichever codemark process dispatches them.
    #[serde(default)]
    pub address: Option<String>,
}

fn default_push() -> bool {
    true
}

impl AgentSession {
    /// A session for `kind`. Replies are pushed unless the kind is `pull`;
    /// see [`AgentSession::with_push`].
    pub fn new(kind: impl Into<String>, label: Option<String>) -> Self {
        let now = now_rfc3339();
        let kind = kind.into();
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            push: kind != "pull",
            kind,
            label,
            external_ref: None,
            pid: Some(std::process::id() as i64),
            started_at: now.clone(),
            heartbeat_at: now,
            ended_at: None,
            address: None,
        }
    }

    /// This session with replies pushed (`true`) or pulled (`false`).
    pub fn with_push(self, push: bool) -> Self {
        Self { push, ..self }
    }

    /// Name to show for the agent: its label, else its kind.
    pub fn display_name(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.kind)
    }

    /// Whether the session is running: not ended, heartbeat recent.
    pub fn is_live(&self) -> bool {
        self.ended_at.is_none()
            && age_secs(&self.heartbeat_at).is_some_and(|age| age <= SESSION_LIVE_SECS)
    }

    /// Whether the session's agent only pulls replies on its next turn
    /// (nothing pushes them), so the TUI says "waiting for its next turn"
    /// instead of showing a spinner.
    pub fn is_pull_only(&self) -> bool {
        !self.push
    }
}

/// Agent names `@mentioned` in `body`, lowercased, in order, without
/// duplicates. A mention is `@` followed by letters, digits, `_` or `-`, not
/// preceded by a word character (so `me@example.com` is not one), and not
/// inside a backtick code span or fence.
pub fn mentions(body: &str) -> Vec<String> {
    #[derive(Clone, Copy)]
    enum Code {
        /// An inline span: closes at the next run of exactly this length.
        Span(usize),
        /// A fenced block (a run of 3+ at a line start): closes at a line
        /// start with a run at least this long, or runs to the end.
        Block(usize),
    }
    // Whether the backtick run at byte `at` starts its line (after at most
    // three spaces), as a fence must.
    let at_line_start = |at: usize| {
        let line = &body[body[..at].rfind('\n').map_or(0, |n| n + 1)..at];
        line.len() <= 3 && line.chars().all(|c| c == ' ')
    };
    // Whether the rest of the line from byte `from` holds a backtick.
    let opening_line_has_backtick = |from: usize| {
        let rest = &body[from..];
        rest[..rest.find('\n').unwrap_or(rest.len())].contains('`')
    };
    // A run of `run` backticks right at byte `from` or later, alone.
    let has_closing_run = |from: usize, run: usize| {
        let rest = &body[from..];
        let mut k = 0;
        while let Some(p) = rest[k..].find('`') {
            let start = k + p;
            let len = rest[start..].chars().take_while(|&c| c == '`').count();
            if len == run {
                return true;
            }
            k = start + len;
        }
        false
    };

    let mut out: Vec<String> = Vec::new();
    let mut code: Option<Code> = None;
    let mut prev: Option<char> = None;
    let mut chars = body.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '`' {
            let mut run = 1;
            while chars.next_if(|&(_, ch)| ch == '`').is_some() {
                run += 1;
            }
            let after = i + run;
            code = match code {
                // A fence's opening line holds no other backtick
                // (CommonMark); "```code``` @pi" is an inline span.
                None if run >= 3 && at_line_start(i) && !opening_line_has_backtick(after) => {
                    Some(Code::Block(run))
                }
                // An opening run with no matching close is literal text.
                None if has_closing_run(after, run) => Some(Code::Span(run)),
                None => None,
                Some(Code::Span(open)) if open == run => None,
                Some(Code::Block(open)) if run >= open && at_line_start(i) => None,
                open => open,
            };
            prev = Some('`');
            continue;
        }
        if c == '@'
            && code.is_none()
            && !prev.is_some_and(|p| p.is_alphanumeric() || matches!(p, '_' | '.' | '-'))
        {
            let rest = &body[i + 1..];
            let len = rest
                .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
                .unwrap_or(rest.len());
            let name = rest[..len].trim_end_matches('-').to_ascii_lowercase();
            if !name.is_empty() && !out.contains(&name) {
                out.push(name);
            }
        }
        prev = Some(c);
    }
    out
}

/// The name `@` reaches an agent labelled `label` by: the label in kebab
/// case, lowercased, each run of characters a mention can't hold (spaces,
/// dots, non-ASCII letters...) turned into one `-`, so `Review Agent` is
/// `@review-agent`. Empty when nothing in the label can be mentioned.
pub fn mention_handle(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    for c in label.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(out.trim_end_matches('-').len());
    out
}

/// Whether `session`'s label is `@name`: the same once both are in
/// [`mention_handle`] form, so `@review-agent` reaches `Review Agent`.
pub fn is_labelled(session: &AgentSession, name: &str) -> bool {
    let name = mention_handle(name);
    !name.is_empty() && session.label.as_deref().is_some_and(|l| mention_handle(l) == name)
}

/// Whether `session` answers to `@name`: its label (see [`is_labelled`]) or
/// its kind, ignoring case.
pub fn answers_to(session: &AgentSession, name: &str) -> bool {
    is_labelled(session, name) || is_kind(session, name)
}

/// Whether `@name` names the session's kind: the kind itself, or its first
/// word (`@claude` for `claude-code`).
pub fn is_kind(session: &AgentSession, name: &str) -> bool {
    session.kind.eq_ignore_ascii_case(name)
        || session.kind.split('-').next().is_some_and(|k| k.eq_ignore_ascii_case(name))
}

/// Whether anything can reach the session: it has an address to push to,
/// or it pulls its replies. A pushed session without an address is a
/// leftover of an adapter codemark no longer ships.
pub fn is_reachable(session: &AgentSession) -> bool {
    session.address.is_some() || !session.push
}

/// Where a delivery is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryStatus {
    /// Written with the reply; no adapter has picked it up yet.
    Queued,
    /// Pushed into the agent; waiting for its answer.
    Delivered,
    /// The agent answered in the thread.
    Answered,
    Failed,
    Expired,
    Cancelled,
}

impl DeliveryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Delivered => "delivered",
            Self::Answered => "answered",
            Self::Failed => "failed",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "queued" => Self::Queued,
            "delivered" => Self::Delivered,
            "answered" => Self::Answered,
            "failed" => Self::Failed,
            "expired" => Self::Expired,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }

    /// Whether the user is still waiting on the agent.
    pub fn is_open(self) -> bool {
        matches!(self, Self::Queued | Self::Delivered)
    }
}

/// One user reply that must reach an agent session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    /// The user's reply.
    pub comment_id: String,
    /// Root comment of the thread.
    pub thread_id: String,
    pub session_id: String,
    pub status: DeliveryStatus,
    pub created_at: String,
    pub delivered_at: Option<String>,
    pub answered_at: Option<String>,
    pub answer_comment_id: Option<String>,
    pub error: Option<String>,
}

impl Delivery {
    pub fn new(comment_id: &str, thread_id: &str, session_id: &str) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            comment_id: comment_id.to_string(),
            thread_id: thread_id.to_string(),
            session_id: session_id.to_string(),
            status: DeliveryStatus::Queued,
            created_at: now_rfc3339(),
            delivered_at: None,
            answered_at: None,
            answer_comment_id: None,
            error: None,
        }
    }

    /// Whether a delivered reply has gone unanswered past the expiry.
    pub fn is_overdue(&self) -> bool {
        self.status == DeliveryStatus::Delivered
            && self
                .delivered_at
                .as_deref()
                .and_then(age_secs)
                .is_some_and(|age| age > DELIVERY_EXPIRY_SECS)
    }
}

/// The agent side of one thread, as the TUI shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadAgentState {
    /// The session the thread is waiting on: the one its newest delivery
    /// went to (an `@mention` can go to another agent than the owner), else
    /// the owner.
    pub session: AgentSession,
    /// The newest delivery on the thread, if any.
    pub latest: Option<Delivery>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_are_names_after_at_outside_code_and_emails() {
        assert_eq!(mentions("@claude what is this?"), ["claude"]);
        assert_eq!(mentions("ask @Codex, then @claude-code."), ["codex", "claude-code"]);
        assert_eq!(mentions("@claude and again @CLAUDE"), ["claude"]);
        assert!(mentions("mail me@example.com").is_empty());
        assert!(mentions("see `@types/node` and\n```\n@decorator\n```").is_empty());
        assert!(mentions("just an @ sign, and @- too").is_empty());
        assert_eq!(mentions("(@pi)"), ["pi"]);
    }

    #[test]
    fn a_session_answers_to_its_label_or_kind() {
        let s = AgentSession::new("claude-code", Some("claude".into()));
        assert!(answers_to(&s, "claude") && answers_to(&s, "Claude-Code"));
        assert!(!answers_to(&s, "codex"));
        assert!(answers_to(&AgentSession::new("codex", None), "codex"));
        // A kind answers to its first word.
        assert!(answers_to(
            &AgentSession::new("claude-code", Some("agent-messaging".into())),
            "claude"
        ));
        assert!(!answers_to(&AgentSession::new("claude-code", None), "code"));
    }

    #[test]
    fn a_label_with_spaces_is_mentioned_in_kebab_case() {
        assert_eq!(mention_handle("Review Agent"), "review-agent");
        assert_eq!(mention_handle("  fix: the  login bug. "), "fix-the-login-bug");
        assert_eq!(mention_handle("agent-messaging"), "agent-messaging");
        assert_eq!(mention_handle("v1.2_beta"), "v1-2_beta");
        assert_eq!(mention_handle("é"), "");
        let s = AgentSession::new("claude-code", Some("Review Agent".into()));
        assert!(answers_to(&s, "review-agent") && answers_to(&s, "Review Agent"));
        assert!(!answers_to(&s, "review"));
        assert!(!is_labelled(&AgentSession::new("pi", Some("é".into())), "é"));
    }

    #[test]
    fn a_session_waits_for_its_next_turn_only_without_push() {
        assert!(!AgentSession::new("claude-code", None).is_pull_only());
        // `pull` (`codemark agent register`) defaults to pulling.
        assert!(AgentSession::new("pull", None).is_pull_only());
        let codex = AgentSession::new("codex", None).with_push(false);
        assert!(codex.is_pull_only());
    }

    #[test]
    fn sessions_serialized_before_push_existed_still_push() {
        let mut v = serde_json::to_value(AgentSession::new("pi", None)).unwrap();
        v.as_object_mut().unwrap().remove("push");
        let s: AgentSession = serde_json::from_value(v).unwrap();
        assert!(s.push);
    }

    #[test]
    fn status_round_trips() {
        for s in [
            DeliveryStatus::Queued,
            DeliveryStatus::Delivered,
            DeliveryStatus::Answered,
            DeliveryStatus::Failed,
            DeliveryStatus::Expired,
            DeliveryStatus::Cancelled,
        ] {
            assert_eq!(DeliveryStatus::parse(s.as_str()), Some(s));
        }
        assert_eq!(DeliveryStatus::parse("nope"), None);
    }

    #[test]
    fn session_liveness_follows_heartbeat_and_end() {
        let mut s = AgentSession::new("claude-code", Some("claude".into()));
        assert!(s.is_live());
        s.heartbeat_at = "2020-01-01T00:00:00.000Z".into();
        assert!(!s.is_live());
        s.heartbeat_at = now_rfc3339();
        s.ended_at = Some(now_rfc3339());
        assert!(!s.is_live());
    }

    #[test]
    fn overdue_only_when_delivered_long_ago() {
        let mut d = Delivery::new("c", "t", "s");
        assert!(!d.is_overdue());
        d.status = DeliveryStatus::Delivered;
        d.delivered_at = Some(now_rfc3339());
        assert!(!d.is_overdue());
        d.delivered_at = Some("2020-01-01T00:00:00.000Z".into());
        assert!(d.is_overdue());
    }

    #[test]
    fn mentions_skip_code_spans_of_any_fence_length() {
        assert!(mentions("Use ``@claude`` as a literal.").is_empty());
        assert!(mentions("Use `` `@claude` `` as a literal.").is_empty());
        assert_eq!(mentions("`code` then @pi"), vec!["pi"]);
        assert_eq!(mentions("``a`b`` @codex"), vec!["codex"]);
    }

    #[test]
    fn mentions_follow_markdown_code_blocks_and_literal_backticks() {
        // A fenced block may close with a longer fence.
        assert_eq!(mentions("```\n@claude\n`````\nthen @pi"), vec!["pi"]);
        // An unclosed block runs to the end.
        assert!(mentions("```\n@claude").is_empty());
        // A lone backtick is literal text, not the start of code.
        assert_eq!(mentions("it's ` odd, @pi"), vec!["pi"]);
        // Backticks on the opening line make it inline code, not a fence.
        assert_eq!(mentions("```code``` @pi"), vec!["pi"]);
        assert_eq!(mentions("```rust `x`\n@claude"), vec!["claude"]);
        // Backticks inside a block don't end it.
        assert!(mentions("```\nlet x = `@claude`;\n@codex\n```").is_empty());
    }
}
