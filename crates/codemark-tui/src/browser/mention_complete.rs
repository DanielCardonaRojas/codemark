//! `@` type-ahead in the comment draft: the agents a mention can reach.
//!
//! Typing `@` (at the start of a word) opens a list of the running agent
//! sessions a mention would reach, narrowed as you type; Tab or Enter puts
//! the chosen name in. The names are the ones mention routing resolves
//! (`AgentRepo::resolve_mention`): each session's own name, plus a kind
//! (`@claude`, `@opencode`) when exactly one live session has it, since a
//! kind several sessions share goes to none of them.

use codemark_core::engine::agent::is_reachable;
use codemark_core::storage::db::Database;

/// The most names the list shows at once.
pub(super) const MAX_SHOWN: usize = 6;

/// One name the list offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MentionCandidate {
    /// What goes after the `@`.
    pub name: String,
    /// Shown beside it: the agent's kind and, for Claude Code, idle/busy.
    pub detail: String,
}

/// The `@word` being typed: the byte offset of its `@` and the text after it
/// up to `cursor`. `None` when the cursor is not right after one: the `@`
/// must start a word (so `me@example.com` isn't one) and everything between
/// it and the cursor must be a name character.
pub(super) fn active_query(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let before = text.get(..cursor)?;
    let at = before.rfind('@')?;
    let query = &before[at + 1..];
    if !query.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    let starts_word =
        before[..at].chars().next_back().is_none_or(|c| !c.is_alphanumeric() && c != '_');
    // Inside a backtick code span a mention is code, not a mention.
    let in_code = before[..at].matches('`').count() % 2 == 1;
    (starts_word && !in_code).then_some((at, query))
}

/// The names worth offering, from the repo's running sessions: every live,
/// reachable session by its name, then each kind exactly one of them has.
pub(super) fn candidates(db: &Database) -> Vec<MentionCandidate> {
    let sessions: Vec<_> = super::agent_picker::pickable_sessions(db)
        .into_iter()
        .filter(|p| is_reachable(&p.session))
        .collect();
    let mut out: Vec<MentionCandidate> = Vec::new();
    let mut push = |name: &str, detail: String| {
        if !name.is_empty() && !out.iter().any(|c| c.name.eq_ignore_ascii_case(name)) {
            out.push(MentionCandidate { name: name.to_string(), detail });
        }
    };
    for p in &sessions {
        let status = p.status.as_deref().map(|s| format!(" · {s}")).unwrap_or_default();
        push(p.session.display_name(), format!("{}{status}", p.session.kind));
    }
    for p in &sessions {
        let kind = p.session.kind.split('-').next().unwrap_or(&p.session.kind);
        let same =
            sessions.iter().filter(|o| o.session.kind.split('-').next() == Some(kind)).count();
        if same == 1 {
            push(kind, format!("{} · {}", p.session.kind, p.session.display_name()));
        }
    }
    tracing::debug!(target: "codemark::agent", n = out.len(), "mention candidates");
    out
}

/// The candidates matching `query`: names starting with it first, then names
/// containing it, ignoring case, at most [`MAX_SHOWN`].
pub(super) fn filter<'a>(all: &'a [MentionCandidate], query: &str) -> Vec<&'a MentionCandidate> {
    let q = query.to_lowercase();
    let (mut starts, mut contains): (Vec<_>, Vec<_>) = (Vec::new(), Vec::new());
    for c in all {
        let n = c.name.to_lowercase();
        if n.starts_with(&q) {
            starts.push(c);
        } else if n.contains(&q) {
            contains.push(c);
        }
    }
    starts.extend(contains);
    starts.truncate(MAX_SHOWN);
    starts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_the_word_after_an_at_up_to_the_cursor() {
        let t = "hi @cla";
        assert_eq!(active_query(t, t.len()), Some((3, "cla")));
        assert_eq!(active_query("@", 1), Some((0, "")));
        assert_eq!(active_query("(@op", 4), Some((1, "op")));
        assert_eq!(active_query("@agent-mess", 11), Some((0, "agent-mess")));
    }

    #[test]
    fn no_query_mid_word_after_a_space_or_in_code() {
        assert_eq!(active_query("me@exa", 6), None, "an email address");
        assert_eq!(active_query("@claude ", 8), None, "the word is finished");
        assert_eq!(active_query("see `@ty", 8), None, "inside a code span");
        assert_eq!(active_query("no at sign", 10), None);
        // The cursor before the word's end still completes what's before it.
        assert_eq!(active_query("@claude", 4), Some((0, "cla")));
    }

    fn c(name: &str) -> MentionCandidate {
        MentionCandidate { name: name.into(), detail: String::new() }
    }

    #[test]
    fn prefix_matches_come_before_substring_matches() {
        let all = [c("tagging-improvements"), c("agent-messaging"), c("opencode"), c("claude")];
        let names = |q| filter(&all, q).into_iter().map(|c| c.name.as_str()).collect::<Vec<_>>();
        assert_eq!(names("ag"), ["agent-messaging", "tagging-improvements"]);
        assert_eq!(names("OP"), ["opencode"]);
        assert_eq!(names(""), ["tagging-improvements", "agent-messaging", "opencode", "claude"]);
        assert!(names("zz").is_empty());
    }
}
