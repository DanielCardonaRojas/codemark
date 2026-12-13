//! Vim-style `/` search shared by the previews (code and markdown).
//!
//! A [`Search`] holds the query typed into the filter bar while a preview is
//! the filter target, the matches it has in the preview's text, and the match
//! `n` / `N` last landed on. Matching is smartcase (case-insensitive unless the
//! query has an uppercase letter) and line-based: a match never spans lines.
//! Positions are `(line, char column)`, the same units the code preview's
//! cursor uses.

use ratatui::{
    style::Color,
    text::{Line, Span},
};

/// One match: `[start, end)` in chars on `line`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

/// Which match [`Search::jump`] lands on, relative to a position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Jump {
    /// The first match after the position (`n`), wrapping to the first.
    Next,
    /// The last match before the position (`N`), wrapping to the last.
    Prev,
    /// The first match at or after the position, wrapping: where a query
    /// lands while it is still being typed, so extending it keeps the match.
    AtOrAfter,
}

/// A preview's search: query, matches, and the current match.
#[derive(Debug, Clone, Default)]
pub struct Search {
    query: String,
    /// Content key the matches were computed for; `None` when they must be
    /// recomputed (new query, or never computed).
    computed_for: Option<u64>,
    matches: Vec<SearchMatch>,
    /// Index into `matches` of the match last jumped to.
    current: Option<usize>,
}

impl Search {
    /// The query, empty when no search is active.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Whether a search is active: `n` / `N` then cycle its matches.
    pub fn is_active(&self) -> bool {
        !self.query.is_empty()
    }

    /// Set the query. Returns whether it changed; the matches are recomputed
    /// on the next [`Self::refresh`].
    pub fn set_query(&mut self, query: &str) -> bool {
        if self.query == query {
            return false;
        }
        self.query = query.to_string();
        self.computed_for = None;
        self.current = None;
        true
    }

    /// Recompute the matches when the query or the content (identified by
    /// `key`) changed since the last call. `lines` is only read then.
    pub fn refresh<I, S>(&mut self, key: u64, lines: impl FnOnce() -> I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        if self.computed_for == Some(key) {
            return;
        }
        // The current match survives a recompute only where it still is
        // (folding a comment, say); in new code it means nothing.
        let current = self.current.and_then(|i| self.matches.get(i).copied());
        self.matches =
            if self.query.is_empty() { Vec::new() } else { find_matches(lines(), &self.query) };
        self.current = current.and_then(|m| self.matches.iter().position(|&x| x == m));
        self.computed_for = Some(key);
        tracing::debug!(
            target: "codemark::ui",
            query = %self.query,
            matches = self.matches.len(),
            "preview search recomputed"
        );
    }

    /// All matches, in document order.
    pub fn matches(&self) -> &[SearchMatch] {
        &self.matches
    }

    /// Index of the current match, if `n` / `N` (or typing) landed on one.
    pub fn current(&self) -> Option<usize> {
        self.current
    }

    /// Move to the match `jump` picks relative to `from` and make it current.
    /// `None` when there are no matches.
    pub fn jump(&mut self, from: (usize, usize), jump: Jump) -> Option<SearchMatch> {
        if self.matches.is_empty() {
            return None;
        }
        let pos = |m: &SearchMatch| (m.line, m.start);
        let index = match jump {
            Jump::Next => self.matches.iter().position(|m| pos(m) > from).unwrap_or(0),
            Jump::AtOrAfter => self.matches.iter().position(|m| pos(m) >= from).unwrap_or(0),
            Jump::Prev => {
                self.matches.iter().rposition(|m| pos(m) < from).unwrap_or(self.matches.len() - 1)
            }
        };
        self.current = Some(index);
        Some(self.matches[index])
    }

    /// The search count, neovim-style: `[3/17]` on the 3rd of 17 matches,
    /// `[0/17]` before landing on one, `[0/0]` when nothing matches. `None`
    /// without a search.
    pub fn counter(&self) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        let at = self.current.map_or(0, |i| i + 1);
        Some(format!("[{}/{}]", at, self.matches.len()))
    }

    /// The current match, if `n` / `N` (or typing) landed on one.
    pub fn current_match(&self) -> Option<SearchMatch> {
        self.current.and_then(|i| self.matches.get(i).copied())
    }
}

/// Whether `query` matches case-insensitively: it has no uppercase letter.
fn smartcase_insensitive(query: &str) -> bool {
    !query.chars().any(char::is_uppercase)
}

/// Fold `c` for comparison. One char in, one char out, so match columns
/// line up with the original text's chars.
fn fold(c: char, insensitive: bool) -> char {
    if insensitive { c.to_lowercase().next().unwrap_or(c) } else { c }
}

/// Every non-overlapping match of `query` in `lines`, in document order.
pub fn find_matches<S: AsRef<str>>(
    lines: impl IntoIterator<Item = S>,
    query: &str,
) -> Vec<SearchMatch> {
    let insensitive = smartcase_insensitive(query);
    let needle: Vec<char> = query.chars().map(|c| fold(c, insensitive)).collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for (line, text) in lines.into_iter().enumerate() {
        let hay: Vec<char> = text.as_ref().chars().map(|c| fold(c, insensitive)).collect();
        let mut start = 0;
        while start + needle.len() <= hay.len() {
            if hay[start..start + needle.len()] == needle[..] {
                matches.push(SearchMatch { line, start, end: start + needle.len() });
                start += needle.len();
            } else {
                start += 1;
            }
        }
    }
    matches
}

/// `line` with the char ranges in `ranges` (`[start, end)`, in chars across
/// the whole line, non-overlapping) given background `color`, splitting spans
/// at the range edges. Later ranges win where they overlap earlier ones.
pub fn highlight_line(line: &Line<'static>, ranges: &[(usize, usize, Color)]) -> Line<'static> {
    if ranges.is_empty() {
        return line.clone();
    }
    // Each column's color, painted once: later ranges overwrite earlier
    // ones. A per-char scan of every range is quadratic on a line with many
    // matches.
    let width = ranges.iter().map(|&(_, e, _)| e).max().unwrap_or(0);
    let mut colors: Vec<Option<Color>> = vec![None; width];
    for &(s, e, c) in ranges {
        colors[s.min(e)..e].fill(Some(c));
    }
    let bg_at = |col: usize| -> Option<Color> { colors.get(col).copied().flatten() };
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut col = 0;
    for span in &line.spans {
        // Split the span into runs of chars sharing the same background.
        let mut run = String::new();
        let mut run_bg: Option<Option<Color>> = None;
        for c in span.content.chars() {
            let bg = bg_at(col);
            if run_bg.is_some_and(|b| b != bg) {
                let style = run_bg.flatten().map_or(span.style, |c| span.style.bg(c));
                spans.push(Span::styled(std::mem::take(&mut run), style));
            }
            run_bg = Some(bg);
            run.push(c);
            col += 1;
        }
        if !run.is_empty() {
            let style = run_bg.flatten().map_or(span.style, |c| span.style.bg(c));
            spans.push(Span::styled(run, style));
        }
    }
    Line { spans, style: line.style, alignment: line.alignment }
}

/// Style of the search count drawn as virtual text after the current
/// match's line: the current match's amber, so it reads as part of it.
pub fn counter_style() -> ratatui::style::Style {
    ratatui::style::Style::default()
        .fg(crate::theme::SEARCH_CURRENT_BG)
        .add_modifier(ratatui::style::Modifier::BOLD)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(matches: &[SearchMatch]) -> Vec<(usize, usize, usize)> {
        matches.iter().map(|m| (m.line, m.start, m.end)).collect()
    }

    #[test]
    fn smartcase_ignores_case_until_the_query_has_a_capital() {
        let lines = ["Foo foo", "FOO"];
        assert_eq!(ranges(&find_matches(lines, "foo")), [(0, 0, 3), (0, 4, 7), (1, 0, 3)]);
        assert_eq!(ranges(&find_matches(lines, "Foo")), [(0, 0, 3)]);
    }

    #[test]
    fn matches_do_not_overlap_and_columns_count_chars() {
        assert_eq!(ranges(&find_matches(["aaaa"], "aa")), [(0, 0, 2), (0, 2, 4)]);
        // `界` is one char (two cells): columns are chars.
        assert_eq!(ranges(&find_matches(["界x界x"], "x")), [(0, 1, 2), (0, 3, 4)]);
    }

    #[test]
    fn jump_wraps_in_both_directions() {
        let mut search = Search::default();
        search.set_query("x");
        search.refresh(1, || ["x", "", "x x"]);
        assert_eq!(search.matches().len(), 3);
        assert_eq!(search.jump((0, 0), Jump::Next).map(|m| (m.line, m.start)), Some((2, 0)));
        assert_eq!(search.jump((2, 2), Jump::Next).map(|m| (m.line, m.start)), Some((0, 0)));
        assert_eq!(search.jump((0, 0), Jump::Prev).map(|m| (m.line, m.start)), Some((2, 2)));
        assert_eq!(search.jump((0, 0), Jump::AtOrAfter).map(|m| (m.line, m.start)), Some((0, 0)));
        assert_eq!(search.counter().as_deref(), Some("[1/3]"));
    }

    #[test]
    fn refresh_recomputes_only_on_new_query_or_content() {
        let mut search = Search::default();
        search.set_query("a");
        search.refresh(1, || ["a"]);
        // Same key: the closure isn't consulted.
        search.refresh(1, || -> [&str; 0] { panic!("recomputed") });
        search.refresh(2, || ["a a"]);
        assert_eq!(search.matches().len(), 2);
        assert!(!search.set_query("a"));
        assert!(search.set_query(""));
        search.refresh(2, || ["a a"]);
        assert!(search.matches().is_empty());
        assert!(!search.is_active());
        assert_eq!(search.counter(), None);
    }

    #[test]
    fn highlight_line_splits_spans_at_match_edges() {
        let line = Line::from(vec![Span::raw("ab"), Span::raw("cd")]);
        let out = highlight_line(&line, &[(1, 3, Color::Red)]);
        let parts: Vec<(&str, Option<Color>)> =
            out.spans.iter().map(|s| (s.content.as_ref(), s.style.bg)).collect();
        assert_eq!(
            parts,
            [("a", None), ("b", Some(Color::Red)), ("c", Some(Color::Red)), ("d", None)]
        );
    }
}
