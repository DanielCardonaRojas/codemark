//! Classify how well a generated query pins down the code it was made for.
//!
//! The query generator is judged by what happens when its query runs again on
//! the same file: does it find the selected code, only that, and if not, can
//! resolution still recover it? [`classify`] answers that for one selection
//! with exactly one [`Outcome`], so the ambiguity fixtures and the sweep over
//! real code (`tests/ambiguity.rs`) measure the generator the same way.
//!
//! Nothing here names a node kind: the outcome is read off the matches alone,
//! so it holds for every grammar, built-in or downloaded.

use std::fmt;

use tree_sitter::{Language, Tree};

use crate::engine::hash::content_hash;
use crate::error::Error;
use crate::parser::profile::Profile;
use crate::query::{generator, matcher};

/// What a generated query does when it is run again on the same file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Outcome {
    /// The query matches once, and the match is the selected code.
    Unique,
    /// The query matches several nodes; the stored content hash picks out the
    /// selected one. Survives edits elsewhere, but not edits to the target.
    Fallback,
    /// Generation refused: no query it could build was unique.
    Ambiguous,
    /// The query resolves to code other than the selection. Worse than
    /// failing, because the bookmark silently points at the wrong place.
    WrongNode,
    /// Generation failed for another reason (an uncompilable query, no node
    /// at the range).
    Error,
}

impl Outcome {
    pub const ALL: [Outcome; 5] = [
        Outcome::Unique,
        Outcome::Fallback,
        Outcome::Ambiguous,
        Outcome::WrongNode,
        Outcome::Error,
    ];

    /// The kebab-case name used in fixture files and the sweep baseline.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Unique => "unique",
            Outcome::Fallback => "fallback",
            Outcome::Ambiguous => "ambiguous",
            Outcome::WrongNode => "wrong-node",
            Outcome::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<Outcome> {
        Outcome::ALL.into_iter().find(|o| o.as_str() == s)
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The result of [`classify`], with enough detail to explain it.
#[derive(Debug, Clone)]
pub struct Classification {
    pub outcome: Outcome,
    /// The generated query, when generation succeeded.
    pub query: Option<String>,
    /// How many nodes the query matched (0 when generation failed).
    pub matches: usize,
    /// The range resolution would land on, when it lands anywhere.
    pub resolved: Option<(usize, usize)>,
    /// The generator's error, or why the result counts as a wrong node.
    pub detail: String,
}

/// Generate a query for `byte_range`, run it, and classify the result.
///
/// The selection counts as found when the resolved node lies within the
/// selected lines and ends on the same line as the selection. That accepts a
/// declaration found without its decorator or attribute line, and rejects an
/// enclosing body or a look-alike elsewhere in the file.
pub fn classify(
    tree: &Tree,
    source: &[u8],
    byte_range: (usize, usize),
    language: &Language,
    profile: &Profile,
) -> Classification {
    let failed = |outcome, detail: String| Classification {
        outcome,
        query: None,
        matches: 0,
        resolved: None,
        detail,
    };
    let generated = match generator::generate_query(tree, source, byte_range, language, profile) {
        Ok(generated) => generated,
        Err(Error::AmbiguousQuery(msg)) => return failed(Outcome::Ambiguous, msg),
        Err(e) => return failed(Outcome::Error, e.to_string()),
    };
    let matches = match matcher::run_query(&generated.query, tree, source, language) {
        Ok(matches) => matches,
        Err(e) => {
            return Classification {
                query: Some(generated.query),
                ..failed(Outcome::Error, e.to_string())
            };
        }
    };

    let selection = trim(source, byte_range);
    let found = |range: (usize, usize)| lands_on(source, range, selection);
    let target_hash = content_hash(&String::from_utf8_lossy(
        &source[generated.byte_range.0..generated.byte_range.1],
    ));
    // What resolution does with these matches: one match is taken as is;
    // several are told apart by content hash, which needs the target's hash to
    // be unique among them.
    let resolved = if matches.len() == 1 {
        Some(matches[0].byte_range)
    } else {
        let mut same_text = matches.iter().filter(|m| content_hash(&m.node_text) == target_hash);
        match (same_text.next(), same_text.next()) {
            (Some(m), None) => Some(m.byte_range),
            _ => None,
        }
    };
    let (outcome, detail) = match resolved {
        Some(range) if found(range) && matches.len() == 1 => (Outcome::Unique, String::new()),
        Some(range) if found(range) => (Outcome::Fallback, String::new()),
        Some(range) => (
            Outcome::WrongNode,
            format!(
                "resolves to lines {}-{}, selection is lines {}-{}",
                line_of(source, range.0),
                line_of(source, range.1.saturating_sub(1)),
                line_of(source, selection.0),
                line_of(source, selection.1.saturating_sub(1)),
            ),
        ),
        None => (
            Outcome::WrongNode,
            format!("{} matches, none told apart by content hash", matches.len()),
        ),
    };
    Classification {
        outcome,
        query: Some(generated.query),
        matches: matches.len(),
        resolved,
        detail,
    }
}

/// Whether `range` lies within the lines of `selection` and ends on its last
/// line.
pub fn lands_on(source: &[u8], range: (usize, usize), selection: (usize, usize)) -> bool {
    let range = trim(source, range);
    let first = line_of(source, selection.0);
    let last = line_of(source, selection.1.saturating_sub(1));
    line_of(source, range.0) >= first
        && line_of(source, range.1.saturating_sub(1)) == last
        && range.0 < range.1
}

/// 1-based line of `byte`.
pub fn line_of(source: &[u8], byte: usize) -> usize {
    source[..byte.min(source.len())].iter().filter(|&&b| b == b'\n').count() + 1
}

/// `range` without leading and trailing whitespace.
fn trim(source: &[u8], (mut start, mut end): (usize, usize)) -> (usize, usize) {
    while start < end && source[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && source[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    (start, end)
}
