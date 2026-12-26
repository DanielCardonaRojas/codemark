//! Anchoring comments to a node inside their bookmark.
//!
//! A comment may carry a tree-sitter query that points at part of its bookmark
//! (a call, a branch, a parameter). The query is *relative to the bookmark's
//! deepest landmark*: the innermost landmark node (function, method, impl,
//! class...) that contains the bookmark's target, or the target itself when no
//! landmark encloses it. A comment can reach anything inside that node and
//! nothing outside it.
//!
//! Resolution is two steps: the bookmark resolves first (with its own
//! healing), then the comment's query runs rooted at the landmark found from
//! the bookmark's resolved range. A comment therefore never outlives its
//! bookmark, and needs no healing logic of its own.
//!
//! Comments without a query are about the whole bookmark and are untouched by
//! this module.

use tree_sitter::{Language as TsLanguage, Node, Tree};

use crate::engine::hash;
use crate::error::{Error, Result};
use crate::parser::languages::{Language, Parser};
use crate::parser::profile::Profile;
use crate::query::{generator, matcher};

/// Longest landmark or snippet text kept in messages and anchor hints.
const SNIPPET_CHARS: usize = 80;

/// The stored form of a comment's anchor, as produced at creation time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentAnchor {
    /// Tree-sitter query relative to the bookmark's deepest landmark; holds a
    /// `@target` capture.
    pub query: String,
    /// Hash of the target node's text, used to break ties when the query
    /// matches more than once inside the landmark.
    pub content_hash: String,
    /// Where the anchor pointed when it was made (`L12-L14: <first line>`),
    /// shown when the anchor no longer resolves.
    pub anchor_hint: String,
}

/// Where a comment's anchor lands in the current code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnchorState {
    /// No query: the comment is about the bookmark as a whole.
    Bookmark,
    /// The query matched inside the landmark.
    Anchored(AnchoredRange),
    /// The bookmark resolved but the comment's query matched nothing inside
    /// its landmark.
    Orphaned,
    /// The bookmark itself did not resolve, so there is no landmark to run
    /// the query in. The comment re-resolves once the bookmark heals.
    Suspended,
}

impl AnchorState {
    /// Stable lowercase name, used in JSON output.
    pub fn as_str(&self) -> &'static str {
        match self {
            AnchorState::Bookmark => "bookmark",
            AnchorState::Anchored(_) => "anchored",
            AnchorState::Orphaned => "orphaned",
            AnchorState::Suspended => "suspended",
        }
    }
}

/// A resolved anchor's position in the current file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchoredRange {
    pub byte_range: (usize, usize),
    /// 0-indexed.
    pub start_line: usize,
    /// 0-indexed.
    pub end_line: usize,
    /// Whether the matched text still hashes to the stored `content_hash`.
    pub hash_matches: bool,
}

/// The bookmark's deepest landmark: the innermost landmark node enclosing (or
/// equal to) the node at `target_range`, or that node itself when no landmark
/// encloses it.
///
/// When several nested nodes share `target_range` exactly, the outermost is
/// taken as the target so the scope is never narrower than the bookmark.
pub fn deepest_landmark<'t>(
    tree: &'t Tree,
    target_range: (usize, usize),
    profile: &Profile,
) -> Node<'t> {
    let root = tree.root_node();
    let mut target = root.descendant_for_byte_range(target_range.0, target_range.1).unwrap_or(root);
    while let Some(parent) = target.parent()
        && parent.start_byte() == target.start_byte()
        && parent.end_byte() == target.end_byte()
    {
        target = parent;
    }
    // A bookmark on a lone token (a closing `}` or `)`) has no node a query
    // could name inside it: scope it to the node the token belongs to.
    while !target.is_named()
        && let Some(parent) = target.parent()
    {
        target = parent;
    }

    let mut current = Some(target);
    while let Some(node) = current {
        if generator::is_scope_landmark(node, profile) {
            return node;
        }
        current = node.parent();
    }
    target
}

/// Generate the anchor for a comment on `comment_range`, inside the bookmark
/// whose resolved target spans `bookmark_range`.
///
/// Errors with [`Error::CommentOutOfScope`] when `comment_range` is not
/// inside the bookmark's deepest landmark.
pub fn generate_comment_anchor(
    tree: &Tree,
    source: &str,
    language: &TsLanguage,
    profile: &Profile,
    bookmark_range: (usize, usize),
    comment_range: (usize, usize),
) -> Result<CommentAnchor> {
    let landmark = deepest_landmark(tree, bookmark_range, profile);
    // A line selection carries its indentation and newline; judge the code
    // itself, or the last statement of a function would fall "outside" it.
    let comment_range = snap_point_to_line(
        source,
        trim_whitespace(source, comment_range),
        (landmark.start_byte(), landmark.end_byte()),
    );
    if comment_range.0 < landmark.start_byte() || comment_range.1 > landmark.end_byte() {
        tracing::debug!(
            target: "codemark::comments",
            landmark = landmark.kind(),
            ?comment_range,
            "comment range outside the bookmark's deepest landmark"
        );
        return Err(Error::CommentOutOfScope {
            landmark: first_line(&source[landmark.byte_range()]),
            start_line: landmark.start_position().row + 1,
            end_line: landmark.end_position().row + 1,
        });
    }

    let generated = generator::generate_scoped_query(
        tree,
        source.as_bytes(),
        comment_range,
        landmark,
        language,
        profile,
    )?;
    let (start, end) = generated.byte_range;
    let text = &source[start..end];
    let start_line = line_of(source, start);
    let end_line = line_of(source, end);
    tracing::debug!(
        target: "codemark::comments",
        landmark = landmark.kind(),
        target = %generated.target_node_type,
        query = %generated.query,
        "generated comment anchor"
    );
    Ok(CommentAnchor {
        query: generated.query,
        content_hash: hash::content_hash(text),
        anchor_hint: format!("L{}-L{}: {}", start_line + 1, end_line + 1, first_line(text)),
    })
}

/// The code a new bookmark should cover so a comment on `comment_range` can
/// anchor inside it: the deepest landmark enclosing the comment (its
/// function, method, type...), or the comment's own node when no landmark
/// encloses it.
///
/// Errors when that would be the whole file (a selection spanning several
/// top-level items, say): a bookmark on the file says nothing.
pub fn bookmark_range_for_comment(
    source: &str,
    language: &Language,
    comment_range: (usize, usize),
) -> Result<(usize, usize)> {
    let mut parser = Parser::new(language.clone())?;
    let tree = parser.parse(source.as_bytes())?;
    let comment_range =
        snap_point_to_line(source, trim_whitespace(source, comment_range), (0, source.len()));
    let scope = deepest_landmark(&tree, comment_range, language.profile());
    if scope.parent().is_none() {
        return Err(Error::Input(
            "Select code inside a single function or type to bookmark it".into(),
        ));
    }
    tracing::debug!(
        target: "codemark::comments",
        scope = scope.kind(),
        ?comment_range,
        "bookmark scope for an out-of-scope comment"
    );
    Ok((scope.start_byte(), scope.end_byte()))
}

/// Resolve a comment's anchor against the current code.
///
/// `bookmark_range` is the bookmark's resolved target, or `None` when the
/// bookmark failed to resolve. `query` and `content_hash` are the comment's
/// stored anchor fields.
pub fn resolve_comment_anchor(
    tree: &Tree,
    source: &str,
    language: &TsLanguage,
    profile: &Profile,
    bookmark_range: Option<(usize, usize)>,
    query: Option<&str>,
    content_hash: Option<&str>,
) -> AnchorState {
    let Some(query) = query else {
        return AnchorState::Bookmark;
    };
    let Some(bookmark_range) = bookmark_range else {
        return AnchorState::Suspended;
    };
    let landmark = deepest_landmark(tree, bookmark_range, profile);
    let matches = match matcher::run_query_in(query, landmark, source.as_bytes(), language) {
        Ok(matches) => matches,
        Err(e) => {
            tracing::debug!(target: "codemark::comments", error = %e, "comment query failed to run");
            return AnchorState::Orphaned;
        }
    };

    let hashed = |m: &matcher::MatchResult| hash::content_hash(&m.node_text);
    let chosen = match matches.len() {
        0 => None,
        1 => matches.first(),
        _ => content_hash
            .and_then(|stored| matches.iter().find(|m| hashed(m) == stored))
            .or_else(|| matches.first()),
    };
    tracing::debug!(
        target: "codemark::comments",
        landmark = landmark.kind(),
        matches = matches.len(),
        "resolved comment anchor"
    );
    match chosen {
        Some(m) => AnchorState::Anchored(AnchoredRange {
            byte_range: m.byte_range,
            start_line: m.start_point.0,
            end_line: m.end_point.0,
            hash_matches: content_hash.is_some_and(|stored| hashed(m) == stored),
        }),
        None => AnchorState::Orphaned,
    }
}

/// [`generate_comment_anchor`] for callers holding source text and a
/// codemark [`Language`] rather than a parsed tree.
pub fn generate_comment_anchor_from_source(
    source: &str,
    language: &Language,
    bookmark_range: (usize, usize),
    comment_range: (usize, usize),
) -> Result<CommentAnchor> {
    let mut parser = Parser::new(language.clone())?;
    let tree = parser.parse(source.as_bytes())?;
    let ts_language = parser.language().clone();
    generate_comment_anchor(
        &tree,
        source,
        &ts_language,
        language.profile(),
        bookmark_range,
        comment_range,
    )
}

/// Resolve many anchors in one file with a single parse. Each entry is a
/// comment's `(query, content_hash)`; the result is in the same order.
pub fn resolve_comment_anchors_from_source(
    source: &str,
    language: &Language,
    bookmark_range: Option<(usize, usize)>,
    anchors: &[(Option<&str>, Option<&str>)],
) -> Result<Vec<AnchorState>> {
    // Without an anchored comment or a resolved bookmark there is nothing to
    // run, so answer without parsing: a parse error must not hide these.
    if bookmark_range.is_none() || anchors.iter().all(|(query, _)| query.is_none()) {
        return Ok(anchors
            .iter()
            .map(
                |(query, _)| {
                    if query.is_some() { AnchorState::Suspended } else { AnchorState::Bookmark }
                },
            )
            .collect());
    }
    let mut parser = Parser::new(language.clone())?;
    let tree = parser.parse(source.as_bytes())?;
    let ts_language = parser.language().clone();
    Ok(anchors
        .iter()
        .map(|(query, hash)| {
            resolve_comment_anchor(
                &tree,
                source,
                &ts_language,
                language.profile(),
                bookmark_range,
                *query,
                *hash,
            )
        })
        .collect())
}

/// `range` without leading or trailing whitespace. A blank range collapses
/// to its start.
fn trim_whitespace(source: &str, (mut start, mut end): (usize, usize)) -> (usize, usize) {
    let bytes = source.as_bytes();
    end = end.min(bytes.len());
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    (start, end)
}

/// A point (empty range) in a line's indentation or past its last
/// character becomes that line's code, as if the whole line were selected.
/// The deepest node at such a point is whatever block encloses the line, so
/// a comment placed with the cursor at column 0 would otherwise anchor to
/// the surrounding `{ ... }` instead of the statement on the line. Points on
/// the code itself, and points on blank lines, are left alone.
///
/// The snapped range is kept inside `scope` (the landmark) when the point is
/// in it: a line shared with code outside the landmark (`    } }`, a method
/// and its `impl` closing together) must not push the comment out of scope.
/// Works on bytes, so a point inside a multi-byte character can't panic.
fn snap_point_to_line(
    source: &str,
    (start, end): (usize, usize),
    (scope_start, scope_end): (usize, usize),
) -> (usize, usize) {
    let bytes = source.as_bytes();
    if start != end || start > bytes.len() {
        return (start, end);
    }
    let line_start = bytes[..start].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let line_end =
        bytes[start..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| start + i);
    let (mut code_start, mut code_end) = trim_whitespace(source, (line_start, line_end));
    if code_start == code_end || (code_start..code_end).contains(&start) {
        return (start, end);
    }
    if (scope_start..=scope_end).contains(&start) {
        code_start = code_start.max(scope_start);
        code_end = code_end.min(scope_end);
        if code_start >= code_end {
            return (start, end);
        }
    }
    tracing::debug!(
        target: "codemark::comments",
        point = start,
        line = ?(code_start, code_end),
        "comment point outside the line's code; anchoring the line"
    );
    (code_start, code_end)
}

/// 0-indexed line holding byte `offset`.
fn line_of(source: &str, offset: usize) -> usize {
    source.as_bytes()[..offset.min(source.len())].iter().filter(|b| **b == b'\n').count()
}

/// First non-blank line of `text`, trimmed and cut to [`SNIPPET_CHARS`].
fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    if line.chars().count() > SNIPPET_CHARS {
        let cut: String = line.chars().take(SNIPPET_CHARS - 1).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::grammar;

    /// A bookmark on one `match` arm inside `parse`, with a sibling method
    /// and duplicated statements to force scoping and disambiguation.
    const RUST: &str = r#"struct Parser;

impl Parser {
    fn parse(&self, input: &str) -> usize {
        let tokens = lex(input);
        match tokens {
            0 => helper(1),
            _ => helper(2),
        }
    }

    fn other(&self) -> usize {
        let tokens = lex("x");
        helper(1)
    }
}

fn lex(s: &str) -> usize { s.len() }
fn helper(n: usize) -> usize { n }
"#;

    fn range_of(source: &str, needle: &str) -> (usize, usize) {
        let start = source.find(needle).unwrap_or_else(|| panic!("{needle:?} not in source"));
        (start, start + needle.len())
    }

    fn nth_range_of(source: &str, needle: &str, n: usize) -> (usize, usize) {
        let start = source
            .match_indices(needle)
            .nth(n)
            .unwrap_or_else(|| panic!("{needle:?} #{n} not in source"))
            .0;
        (start, start + needle.len())
    }

    fn generate(source: &str, bookmark: &str, comment: (usize, usize)) -> Result<CommentAnchor> {
        generate_comment_anchor_from_source(
            source,
            &grammar("rust"),
            range_of(source, bookmark),
            comment,
        )
    }

    fn resolve(
        source: &str,
        bookmark: Option<(usize, usize)>,
        anchor: &CommentAnchor,
    ) -> AnchorState {
        resolve_comment_anchors_from_source(
            source,
            &grammar("rust"),
            bookmark,
            &[(Some(anchor.query.as_str()), Some(anchor.content_hash.as_str()))],
        )
        .unwrap()
        .remove(0)
    }

    fn anchored_text<'s>(source: &'s str, state: &AnchorState) -> &'s str {
        match state {
            AnchorState::Anchored(r) => &source[r.byte_range.0..r.byte_range.1],
            other => panic!("expected an anchored comment, got {other:?}"),
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn deepest_landmark_is_the_enclosing_function() {
        let source = RUST;
        let mut parser = Parser::new(grammar("rust")).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        let arm = range_of(source, "0 => helper(1)");
        let landmark = deepest_landmark(&tree, arm, grammar("rust").profile());
        assert_eq!(landmark.kind(), "function_item");
        assert!(source[landmark.byte_range()].starts_with("fn parse"));
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn landmark_bookmark_is_its_own_scope() {
        let source = RUST;
        let mut parser = Parser::new(grammar("rust")).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        let fn_start = source.find("fn other").unwrap();
        let fn_end = source[fn_start..].find("\n    }\n").unwrap() + fn_start + 6;
        let landmark = deepest_landmark(&tree, (fn_start, fn_end), grammar("rust").profile());
        assert!(source[landmark.byte_range()].starts_with("fn other"));
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn anchors_a_node_outside_the_target_but_inside_the_landmark() {
        let source = RUST;
        // Bookmark the match arm; comment on the `let tokens` line above it.
        let comment = range_of(source, "let tokens = lex(input);");
        let anchor = generate(source, "0 => helper(1)", comment).unwrap();
        assert!(anchor.query.contains("@target"), "{}", anchor.query);
        assert!(anchor.anchor_hint.starts_with("L5-L5: let tokens"), "{}", anchor.anchor_hint);

        let state = resolve(source, Some(range_of(source, "0 => helper(1)")), &anchor);
        assert_eq!(anchored_text(source, &state), "let tokens = lex(input);");
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn rejects_a_comment_outside_the_landmark() {
        let source = RUST;
        // `helper(1)` inside the sibling method `other`.
        let sibling = nth_range_of(source, "helper(1)", 1);
        let err = generate(source, "0 => helper(1)", sibling).unwrap_err();
        match err {
            Error::CommentOutOfScope { landmark, start_line, end_line } => {
                assert!(landmark.starts_with("fn parse"), "{landmark}");
                assert_eq!((start_line, end_line), (4, 10));
            }
            other => panic!("expected CommentOutOfScope, got {other:?}"),
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn an_out_of_scope_comment_gets_its_own_landmark_as_bookmark() {
        let source = RUST;
        let sibling = nth_range_of(source, "helper(1)", 1);
        let scope = bookmark_range_for_comment(source, &grammar("rust"), sibling).unwrap();
        assert!(source[scope.0..scope.1].starts_with("fn other"), "{}", &source[scope.0..scope.1]);
        // A comment on the same code then anchors inside that bookmark.
        let anchor =
            generate_comment_anchor_from_source(source, &grammar("rust"), scope, sibling).unwrap();
        let state = resolve(source, Some(scope), &anchor);
        assert_eq!(anchored_text(source, &state), "helper(1)");
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_comment_spanning_top_level_items_gets_no_bookmark() {
        let source = RUST;
        let start = source.find("fn lex").unwrap();
        let end = source.find("fn helper").unwrap() + 3;
        let err = bookmark_range_for_comment(source, &grammar("rust"), (start, end)).unwrap_err();
        assert!(matches!(err, Error::Input(_)), "{err:?}");
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn query_is_unique_within_the_landmark_only() {
        let source = RUST;
        // `let tokens = lex(...)` appears in both methods; scoped to `parse`
        // the query must resolve to the one in `parse`.
        let comment = range_of(source, "let tokens = lex(input);");
        let anchor = generate(source, "fn parse", comment).unwrap();
        let state = resolve(source, Some(range_of(source, "fn parse")), &anchor);
        assert_eq!(anchored_text(source, &state), "let tokens = lex(input);");
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn follows_the_bookmark_when_code_moves() {
        let source = RUST;
        let anchor = generate(source, "0 => helper(1)", range_of(source, "helper(2)")).unwrap();

        // Insert a new method above `parse`: line numbers shift, structure holds.
        let moved = source.replacen(
            "impl Parser {\n",
            "impl Parser {\n    fn new() -> Self { Parser }\n\n",
            1,
        );
        let state = resolve(&moved, Some(range_of(&moved, "0 => helper(1)")), &anchor);
        assert_eq!(anchored_text(&moved, &state), "helper(2)");
        match state {
            AnchorState::Anchored(r) => {
                assert!(r.hash_matches);
                assert_eq!(r.start_line, 9);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn orphaned_when_the_target_is_gone() {
        let source = RUST;
        let anchor =
            generate(source, "0 => helper(1)", range_of(source, "let tokens = lex(input);"))
                .unwrap();
        let edited = source.replacen("        let tokens = lex(input);\n", "", 1).replacen(
            "match tokens",
            "match lex(input)",
            1,
        );
        let state = resolve(&edited, Some(range_of(&edited, "0 => helper(1)")), &anchor);
        assert_eq!(state, AnchorState::Orphaned);
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn suspended_when_the_bookmark_does_not_resolve() {
        let source = RUST;
        let anchor = generate(source, "0 => helper(1)", range_of(source, "helper(2)")).unwrap();
        assert_eq!(resolve(source, None, &anchor), AnchorState::Suspended);
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn no_query_is_a_whole_bookmark_comment() {
        let states = resolve_comment_anchors_from_source(
            RUST,
            &grammar("rust"),
            None,
            &[(None, None), (None, None)],
        )
        .unwrap();
        assert_eq!(states, vec![AnchorState::Bookmark, AnchorState::Bookmark]);
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn typescript_method_scope() {
        let source = "class Cart {\n  total(items: number[]): number {\n    const sum = items.reduce((a, b) => a + b, 0);\n    return sum;\n  }\n\n  count(items: number[]): number {\n    const sum = items.length;\n    return sum;\n  }\n}\n";
        let lang = grammar("typescript");
        let bookmark = range_of(source, "return sum;");
        let comment = range_of(source, "const sum = items.reduce((a, b) => a + b, 0);");
        let anchor = generate_comment_anchor_from_source(source, &lang, bookmark, comment).unwrap();
        let state = resolve_comment_anchors_from_source(
            source,
            &lang,
            Some(bookmark),
            &[(Some(anchor.query.as_str()), Some(anchor.content_hash.as_str()))],
        )
        .unwrap()
        .remove(0);
        assert!(anchored_text(source, &state).starts_with("const sum = items.reduce"));

        // `count`'s body is outside `total`.
        let outside = nth_range_of(source, "return sum;", 1);
        assert!(matches!(
            generate_comment_anchor_from_source(source, &lang, bookmark, outside),
            Err(Error::CommentOutOfScope { .. })
        ));
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn python_function_scope() {
        let source = "def load(path):\n    data = read(path)\n    if not data:\n        return None\n    return parse(data)\n\n\ndef save(path, data):\n    write(path, data)\n";
        let lang = grammar("python");
        let bookmark = range_of(source, "return parse(data)");
        let comment = range_of(source, "if not data:\n        return None");
        let anchor = generate_comment_anchor_from_source(source, &lang, bookmark, comment).unwrap();
        let state = resolve_comment_anchors_from_source(
            source,
            &lang,
            Some(bookmark),
            &[(Some(anchor.query.as_str()), Some(anchor.content_hash.as_str()))],
        )
        .unwrap()
        .remove(0);
        assert!(anchored_text(source, &state).starts_with("if not data"));
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn whole_line_selections_of_a_last_statement_stay_in_scope() {
        // A line range includes indentation and the newline, which run past
        // the end of the function node for its last statement.
        let source = "def load(path):\n    data = read(path)\n    return parse(data)\n\ndef other():\n    pass\n";
        let lang = grammar("python");
        let bookmark = range_of(source, "data = read(path)");
        let last_line_start = source.find("    return parse").unwrap();
        let last_line_end = source.find("\n\ndef other").unwrap() + 1;
        let anchor = generate_comment_anchor_from_source(
            source,
            &lang,
            bookmark,
            (last_line_start, last_line_end),
        )
        .unwrap();
        assert!(anchor.anchor_hint.contains("return parse(data)"), "{}", anchor.anchor_hint);
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn look_alike_calls_keep_the_selected_one() {
        // `helper(1)` and `helper(2)` share a callee, so no query for the
        // call is unique; the anchor must still be the selected call.
        let source = "fn f() {\n    helper(1);\n    helper(2);\n}\nfn helper(n: u8) {}\n";
        let comment = range_of(source, "helper(2)");
        let anchor = generate(source, "helper(1)", comment).unwrap();
        assert!(anchor.anchor_hint.ends_with("helper(2)"), "{}", anchor.anchor_hint);
        assert_eq!(anchor.content_hash, hash::content_hash("helper(2)"));

        let state = resolve(source, Some(range_of(source, "helper(1)")), &anchor);
        assert_eq!(anchored_text(source, &state), "helper(2)");
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn selecting_the_function_name_stores_what_the_query_captures() {
        // The name lifts to its declaration in the query; the stored hash and
        // hint must describe that captured node, or resolution can't match it.
        let source = RUST;
        let name = {
            let start = source.find("fn parse").unwrap() + 3;
            (start, start + "parse".len())
        };
        let anchor = generate(source, "0 => helper(1)", name).unwrap();
        let state = resolve(source, Some(range_of(source, "0 => helper(1)")), &anchor);
        match state {
            AnchorState::Anchored(r) => {
                assert!(r.hash_matches, "stored hash is the captured node's");
                let text = &source[r.byte_range.0..r.byte_range.1];
                assert!(text.contains("parse"), "{text}");
                assert!(anchor.anchor_hint.contains("parse"), "{}", anchor.anchor_hint);
            }
            other => panic!("expected anchored, got {other:?}"),
        }
    }

    /// Anchor a comment on `comment` inside the bookmark at `bookmark` and
    /// resolve it straight back, returning the text it lands on.
    fn round_trip(
        lang: &str,
        source: &str,
        bookmark: (usize, usize),
        comment: (usize, usize),
    ) -> String {
        let language = grammar(lang);
        let anchor = generate_comment_anchor_from_source(source, &language, bookmark, comment)
            .unwrap_or_else(|e| panic!("anchoring {:?}: {e}", &source[comment.0..comment.1]));
        let state = resolve_comment_anchors_from_source(
            source,
            &language,
            Some(bookmark),
            &[(Some(anchor.query.as_str()), Some(anchor.content_hash.as_str()))],
        )
        .unwrap()
        .remove(0);
        match state {
            AnchorState::Anchored(r) if r.hash_matches => {
                source[r.byte_range.0..r.byte_range.1].to_string()
            }
            other => panic!(
                "comment on {:?} did not resolve back: {other:?}\n{}",
                &source[comment.0..comment.1],
                anchor.query
            ),
        }
    }

    /// Byte offsets of each word start in `needle`'s first occurrence.
    fn word_starts(source: &str, needle: &str) -> Vec<usize> {
        let (start, _) = range_of(source, needle);
        let mut previous_word = false;
        let mut starts = Vec::new();
        for (i, c) in needle.char_indices() {
            let word = c.is_alphanumeric() || c == '_';
            if word && !previous_word {
                starts.push(start + i);
            }
            previous_word = word;
        }
        starts
    }

    // The generator once produced queries that were unique in their scope
    // but pointed elsewhere or nowhere, so these comments were orphaned the
    // moment they were saved. Each case comes from a fixture file.

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_following_sibling_is_not_written_before_the_target() {
        // Go: the name of the *next* var_spec was placed before this one.
        let source = include_str!("../../../../tests/fixtures/go/auth_service.go");
        let line = "ErrInvalidToken            = errors.New(\"invalid token\")";
        let bookmark = range_of(source, line);
        for point in word_starts(source, line) {
            round_trip("go", source, bookmark, (point, point));
        }
        // Java: a parameter, with the one after it as context.
        let source = include_str!("../../../../tests/fixtures/java/AuthService.java");
        let line = "public AuthService(String secret, String issuer) {";
        let bookmark = range_of(source, line);
        for point in word_starts(source, line) {
            round_trip("java", source, bookmark, (point, point));
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn whole_lines_inside_a_decorated_method_anchor() {
        // The path skipped the `decorated_definition` wrapper, so the query
        // asked for a `function_definition` directly under the class body.
        let source = include_str!("../../../../tests/fixtures/python/auth_service.py");
        let bookmark = range_of(source, "# Target: bookmark a decorated method");
        for line in ["@staticmethod", "return AuthService(secret=\"default-secret\")"] {
            let text = round_trip("python", source, bookmark, range_of(source, line));
            assert!(text.contains(line.trim_start_matches('@')), "{line:?} landed on {text:?}");
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_point_in_a_lines_indentation_anchors_its_statement_not_the_block() {
        let source =
            "fn f(ok: bool) -> u8 {\n    if !ok {\n        return 0;\n    }\n    1   \n}\n";
        let ret = source.find("return 0;").unwrap();
        let line_start = source[..ret].rfind('\n').unwrap() + 1;
        let bookmark = range_of(source, "fn f");
        let bookmark = (bookmark.0, source.len() - 1);
        // Column 0, mid-indentation, and just past the line's end.
        let past_end = ret + "return 0;".len();
        for point in [line_start, line_start + 4, past_end] {
            let text = round_trip("rust", source, bookmark, (point, point));
            assert_eq!(text, "return 0;", "point at {point}");
        }
        // A point on the code itself still picks the deepest node there.
        assert_eq!(round_trip("rust", source, bookmark, (ret, ret)), "return 0");
        // Trailing whitespace after the code snaps too.
        let one = source.find("1   ").unwrap();
        assert_eq!(round_trip("rust", source, bookmark, (one + 2, one + 2)), "1");
    }

    #[test]
    fn snapping_stays_inside_the_scope_and_on_char_boundaries() {
        // A method and its `impl` close on one line: the snap stops at the
        // method's brace rather than taking both.
        let source = "impl A {\n    fn f() {\n    } }\n";
        let line = source.find("    } }").unwrap();
        let method_end = line + 5;
        let snapped = snap_point_to_line(source, (line, line), (0, method_end));
        assert_eq!(&source[snapped.0..snapped.1], "}");
        // Points inside a multi-byte character don't panic.
        let source = "fn f() {\n    \"界\"\n}\n";
        let wide = source.find('界').unwrap();
        for point in wide..wide + '界'.len_utf8() {
            snap_point_to_line(source, (point, point), (0, source.len()));
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_selection_across_statements_covers_all_of_them() {
        let source = RUST;
        let bookmark = range_of(source, "0 => helper(1)");
        let start = source.find("let tokens = lex(input);").unwrap();
        let end = source.find("_ => helper(2),").unwrap() + 2;
        let text = round_trip("rust", source, bookmark, (start, end));
        assert!(text.contains("let tokens") && text.contains("match tokens"), "{text:?}");
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_bookmark_on_a_closing_brace_scopes_to_its_block() {
        let source = "fn f() -> u8 {\n    1\n}\n";
        let brace = source.rfind('}').unwrap();
        let text = round_trip("rust", source, (brace, brace + 1), (brace, brace + 1));
        assert!(text.starts_with('{') && text.ends_with('}'), "{text:?}");
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn swift_dictionary_types_get_a_query_that_compiles() {
        // `[String: String]` lends a `name` field from a hidden rule, which
        // the query compiler rejects as an impossible pattern.
        let source = include_str!("../../../../tests/fixtures/swift/api_client.swift");
        let line = "let headers: [String: String]";
        let bookmark = range_of(source, line);
        for point in word_starts(source, line) {
            round_trip("swift", source, bookmark, (point, point));
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn identical_twins_widen_until_the_selection_is_distinguishable() {
        // Same text twice: the hash can't pick the second call, so the anchor
        // widens until it is unique, and must still cover the selected call.
        let source = "fn f() {\n    helper(1);\n    helper(1);\n}\nfn helper(n: u8) {}\n";
        let second = nth_range_of(source, "helper(1)", 1);
        let anchor = generate(source, "helper(1)", second).unwrap();
        let state = resolve(source, Some(range_of(source, "helper(1)")), &anchor);
        match state {
            AnchorState::Anchored(r) => {
                assert!(
                    r.byte_range.0 <= second.0 && second.1 <= r.byte_range.1,
                    "covers the selection"
                );
                assert!(r.hash_matches);
            }
            other => panic!("expected anchored, got {other:?}"),
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn unresolved_bookmarks_report_suspended_without_parsing() {
        // Garbage source: if this parsed and failed, the states would be lost.
        let states = resolve_comment_anchors_from_source(
            "\u{0}\u{0}",
            &grammar("rust"),
            None,
            &[(Some("(x) @target"), None), (None, None)],
        )
        .unwrap();
        assert_eq!(states, vec![AnchorState::Suspended, AnchorState::Bookmark]);
    }
}
