//! `@` type-ahead in the comment draft: the agents a mention can reach.
//!
//! Typing `@` (at the start of a word) opens a list of the running agent
//! sessions a mention would reach, narrowed as you type; Tab or Enter puts
//! the chosen name in. The names are the ones mention routing resolves
//! (`AgentRepo::resolve_mention`): each session's own name, plus a kind
//! (`@claude`, `@opencode`) when exactly one live session has it, since a
//! kind several sessions share goes to none of them.

use codemark_core::engine::agent::{is_reachable, mention_handle, mentions};
use codemark_core::storage::agent_repo::MentionTarget;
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

/// Whether `c` can be part of an agent name after `@`.
fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// What a mention parses as a whole name: `name` is offered only when
/// `@name` reads back as exactly that (a label like `review agent` is not).
fn is_mention_name(name: &str) -> bool {
    !name.is_empty() && mentions(&format!("@{name}")) == [name.to_lowercase()]
}

/// The `@word` being typed: the byte offset of its `@` and the text after it
/// up to `cursor`. `None` unless saving would read it as a mention: the `@`
/// starts a word (so `me@example.com` isn't one) outside code, by the rules
/// of [`mentions`], and only name characters lie between it and the cursor.
pub(super) fn active_query(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let before = text.get(..cursor)?;
    let at = before.rfind('@')?;
    let query = &before[at + 1..];
    if !query.chars().all(is_name_char) {
        return None;
    }
    // Ask the parser itself: put a known name at this `@`, in the whole
    // text (a closing backtick after the cursor matters), and see whether
    // it comes back as a mention.
    // The probe must occur nowhere else in the text, or a mention of it
    // elsewhere would answer for this `@`.
    let mut probe_name = String::from("codemark-completion-probe");
    while text.to_lowercase().contains(&probe_name) {
        probe_name.push('x');
    }
    let probe = format!("{}@{probe_name} {}", &text[..at], &text[word_end(text, cursor)..]);
    mentions(&probe).contains(&probe_name).then_some((at, query))
}

/// The end of the name word the cursor is in: the byte after its last
/// name character.
pub(super) fn word_end(text: &str, cursor: usize) -> usize {
    let rest = &text[cursor..];
    cursor + rest.find(|c: char| !is_name_char(c)).unwrap_or(rest.len())
}

/// The names worth offering: each name that reaches exactly one running
/// session by [`Database::resolve_mention`]: every reachable session's own
/// name (in [`mention_handle`] form, so `Review Agent` is offered as
/// `review-agent`), and a kind (`@pi`, `@claude`) when only one session has
/// it. Names the mention parser would cut short are left out.
pub(super) fn candidates(db: &Database) -> Vec<MentionCandidate> {
    let sessions: Vec<_> = super::agent_picker::pickable_sessions(db)
        .into_iter()
        .filter(|p| is_reachable(&p.session))
        .collect();
    let mut names: Vec<(String, String)> = Vec::new();
    for p in &sessions {
        let status = p.status.as_deref().map(|s| format!(" · {s}")).unwrap_or_default();
        // A label with spaces is offered in kebab case, the form `@` reaches;
        // an unlabelled session goes by its kind, which `@` matches as is.
        let name =
            p.session.label.as_deref().map_or_else(|| p.session.kind.clone(), mention_handle);
        names.push((name, format!("{}{status}", p.session.kind)));
    }
    for p in &sessions {
        let kind = p.session.kind.split('-').next().unwrap_or(&p.session.kind);
        names
            .push((kind.to_string(), format!("{} · {}", p.session.kind, p.session.display_name())));
    }
    let mut out: Vec<MentionCandidate> = Vec::new();
    for (name, detail) in names {
        if out.iter().any(|c| c.name.eq_ignore_ascii_case(&name)) || !is_mention_name(&name) {
            continue;
        }
        let one = matches!(db.resolve_mention(&name), Ok(MentionTarget::One(s)) if s.is_live());
        if one {
            out.push(MentionCandidate { name, detail });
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
        assert_eq!(active_query("see `@ty`", 8), None, "inside a code span");
        assert_eq!(active_query("see ``@ty``", 9), None, "inside a double-backtick span");
        assert_eq!(active_query("a.@op", 5), None, "after a dot");
        assert_eq!(active_query("a-@op", 5), None, "after a dash");
        assert_eq!(active_query("see `@ty", 8), Some((5, "ty")), "a lone backtick is text");
        let t = "@codemark-completion-probe `@pi`";
        assert_eq!(active_query(t, t.len() - 1), None, "the probe's own name elsewhere");
        assert_eq!(active_query("no at sign", 10), None);
        // The cursor before the word's end still completes what's before it.
        assert_eq!(active_query("@claude", 4), Some((0, "cla")));
    }

    #[test]
    fn the_word_ends_at_the_first_non_name_character() {
        assert_eq!(word_end("@opencode is", 5), 9);
        assert_eq!(word_end("@open", 5), 5);
    }

    #[test]
    fn only_names_a_mention_reads_whole_are_offered() {
        assert!(is_mention_name("agent-messaging"));
        assert!(!is_mention_name("review agent"));
        assert!(!is_mention_name(""));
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
