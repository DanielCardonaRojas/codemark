use std::cell::RefCell;
use std::collections::HashMap;

use tree_sitter::{Language, Node, Tree};

use crate::error::{Error, Result};
use crate::parser::profile::Profile;
use crate::query::matcher;

/// A generated tree-sitter query with metadata about the target.
#[derive(Debug)]
pub struct GeneratedQuery {
    pub query: String,
    pub target_node_type: String,
    pub target_name: Option<String>,
    pub byte_range: (usize, usize),
}

/// Context information passed to query strategies.
#[derive(Clone, Debug)]
pub struct QueryContext<'a> {
    pub source: &'a [u8],
    pub language: &'a Language,
    /// Structural metadata for the language being queried. Drives landmark
    /// anchoring so dynamic (WASM) grammars honor their manifest `Profile`.
    pub profile: &'a Profile,
    pub byte_range: (usize, usize),
    pub root: Node<'a>,
    pub tree: &'a Tree,
}

/// Semantic information that can distinguish a node from others of the same type.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub enum SemanticInfo {
    /// For if statements: the condition being tested.
    IfCondition(String),
    /// For call expressions: the function being called.
    CallTarget(String),
    /// For assignments: the variable being assigned.
    AssignmentTarget(String),
    /// For return statements: the value being returned.
    ReturnValue(String),
    /// For binary expressions: the operator.
    BinaryOperator(String),
}

/// One entry in the structural path from root to target.
#[derive(Debug, Clone)]
struct PathEntry {
    node_type: String,
    /// Name info for query generation.
    name_info: Option<NameInfo>,
    /// Semantic info for query generation.
    semantic_info: Option<SemanticInfo>,
    /// Whether this node is a "landmark" (stable named declaration).
    is_landmark: bool,
    /// Sticky breadcrumb tag (e.g., Some("class"), Some("method")) for @sticky captures.
    sticky_tag: Option<String>,
    /// Whether the name node sits *after* the child this path descends into.
    ///
    /// Sibling patterns in a tree-sitter query are an ordered sequence, so they
    /// must appear in the order the grammar produces them. Rust puts the
    /// visibility modifier before the name:
    ///
    /// ```text
    /// struct_item [ -=visibility_modifier  -=struct  name=type_identifier  body=... ]
    /// ```
    ///
    /// so `(struct_item name: (type_identifier) @n (visibility_modifier) @t)` is
    /// an "Impossible pattern" while the reverse order compiles. Emitting the
    /// name first unconditionally made every such bookmark unreachable.
    name_after_child: bool,
    /// The node's byte range, to find it again in the tree.
    byte_range: (usize, usize),
    /// Constraints beyond the name that tell this node apart from look-alikes;
    /// see [`discriminate`]. Empty for almost every query.
    extras: Vec<Extra>,
    /// Fields this node lacks and its look-alikes have, written `!field`.
    negated: Vec<String>,
    /// Child indices of the name node and of the child the path descends
    /// into, so [`Extra`]s can be placed among them in grammar order. Only
    /// set alongside `extras`.
    layout: Option<(Option<usize>, Option<usize>)>,
}

/// A pattern for one child of a path entry, added to tell it apart from
/// look-alikes: a field's leaf (`trait: (type_identifier) @d0`), a fieldless
/// child's leaf, or a keyword token (`"get"`).
#[derive(Debug, Clone)]
struct Extra {
    /// The child's index among its parent's children. Sibling patterns are an
    /// ordered sequence, so this decides where the pattern goes.
    index: usize,
    /// Child pattern. Holds only grammar kinds and fields, and a numbered
    /// placeholder (see [`placeholder`]) where each capture goes, never source
    /// text, so naming the captures cannot rewrite what they compare against.
    pattern: String,
    /// `pattern` without field labels, to retry when the grammar rejects one.
    positional: Option<String>,
    /// The source text each capture must equal, in placeholder order.
    texts: Vec<String>,
    /// The capture names, one per text, assigned when the extra is kept.
    captures: Vec<String>,
}

/// The stand-in for an [`Extra`]'s `k`th capture until it is named.
fn placeholder(k: usize) -> String {
    format!("{CAPTURE_PLACEHOLDER}{k}_")
}

/// One nesting level on the way down to a name, with the field it occupies.
#[derive(Debug, Clone)]
struct NameHop {
    /// The field this node fills in its parent, when the parent declares one.
    field: Option<String>,
    kind: String,
    /// Must be its parent's *only* named child, rendered with anchors as
    /// `(parent . (kind) .)`. An unanchored child pattern ignores any other
    /// children, so a string key's `(string (string_fragment))` would also
    /// match the `city` fragment of `"city\n"`.
    sole: bool,
}

impl NameHop {
    /// Positional — the parent gives this child no field of its own.
    fn positional(kind: impl Into<String>) -> Self {
        Self { field: None, kind: kind.into(), sole: false }
    }

    /// [`NameHop::positional`], anchored as its parent's only named child.
    fn sole(kind: impl Into<String>) -> Self {
        Self { sole: true, ..Self::positional(kind) }
    }

    /// Anchor `pattern` (this hop's rendering) when it must stand alone.
    fn anchored(&self, pattern: String) -> String {
        if self.sole { format!(". {pattern} .") } else { pattern }
    }
}

/// How to query for the "name" of a node.
#[derive(Debug, Clone)]
struct NameInfo {
    /// The field name used in the parent (usually "name", but "type" for Rust impl_item)
    /// If None, the name is matched as a descendant without a specific field.
    field: Option<String>,
    /// The direct name node type (e.g., "simple_identifier" or "user_type")
    direct_type: String,
    /// The hops nested inside `direct_type` on the way to the name, outermost
    /// first — `user_type > type_identifier` is one fieldless `type_identifier`.
    ///
    /// Usually one level, but a wrapper can sit two deep: TS
    /// `export_statement > lexical_declaration > variable_declarator >
    /// identifier` needs two hops, because capturing the declarator would
    /// compare `Foo = 1` against `Foo` and match nothing.
    ///
    /// Each hop keeps the field it occupies in *its own* parent, so the
    /// identifier under a `variable_declarator` renders as `name: (identifier)`.
    /// A bare positional `(identifier)` would also bind the declarator's
    /// `value`, letting a query for `export const Foo = 1` match
    /// `export const Bar = Foo`.
    inner_types: Vec<NameHop>,
    /// The text value to match
    text: String,
}

/// Given a parsed tree and a byte range, generate a tree-sitter query that uniquely
/// identifies the target node.
pub fn generate_query(
    tree: &Tree,
    source: &[u8],
    byte_range: (usize, usize),
    language: &Language,
    profile: &Profile,
) -> Result<GeneratedQuery> {
    let ctx = QueryContext { source, language, profile, byte_range, root: tree.root_node(), tree };

    // 1. Select the tightest meaningful target node
    let mut tightest = find_tightest_node(&ctx.root, ctx.source, ctx.byte_range)?;
    if let Some(landmark) = attached_landmark(tightest.node, ctx.source, ctx.byte_range, profile) {
        tightest = Tightest { node: landmark, member: None };
    }

    // 2. Disambiguate and anchor. A comma-trimmed member is tried first; when
    //    it repeats a sibling, the wider node the selection covers is kept.
    // A selection covering a whole body-like node (`get { ... }`) is that
    // node: step down only into a child holding all of it. A selection inside
    // a body still targets the statement it starts in.
    let whole = trimmed_range(ctx.source, ctx.byte_range)
        == (tightest.node.start_byte(), tightest.node.end_byte());
    let wide = if whole {
        descend_into_bodies_covering(tightest.node, ctx.source, ctx.byte_range)
    } else {
        descend_into_bodies(tightest.node, ctx.source, ctx.byte_range)
    };
    let (node, best) = match tightest.member {
        Some(member) => match disambiguate_query(member, &ctx) {
            Ok(best) if best.is_unique() => (member, best),
            Ok(_) | Err(Error::AmbiguousQuery(_)) => (wide, disambiguate_query(wide, &ctx)?),
            Err(e) => return Err(e),
        },
        None => (wide, disambiguate_query(wide, &ctx)?),
    };
    let query = accept_or_explain(node, best, &ctx)?;

    // The query may capture an ancestor of the selection: a selected name
    // lifts to the node it names (a key to its pair). Report the node it
    // actually captures, since the bookmark's content hash is taken over this
    // range and resolution compares it with what the query finds — reporting
    // the key while capturing the pair made the bookmark drift with no edit.
    // `generate_scoped_query` does the same.
    let node = captured_ancestor(node, &query, &ctx).unwrap_or(node);

    // 3. Extract metadata
    let name = extract_name_info(node, ctx.source)
        .map(|info| info.text)
        .or_else(|| extract_identifier_from_node(node, ctx.source));

    Ok(GeneratedQuery {
        query,
        target_node_type: node.kind().to_string(),
        target_name: name,
        byte_range: (node.start_byte(), node.end_byte()),
    })
}

/// Step from a body node (`block`, `class_body`, ...) down to the child that
/// overlaps `byte_range`, so a selection inside a block targets the statement
/// rather than the whole block. Stops early at a node with semantic info.
fn descend_into_bodies<'t>(
    mut node: Node<'t>,
    source: &[u8],
    byte_range: (usize, usize),
) -> Node<'t> {
    while is_body_node(node.kind()) {
        let mut cursor = node.walk();
        let next = node
            .named_children(&mut cursor)
            .find(|child| child.start_byte() < byte_range.1 && child.end_byte() > byte_range.0);
        let Some(child) = next else { break };
        node = child;
        if extract_semantic_info(node, source).is_some() {
            break;
        }
    }
    node
}

/// [`descend_into_bodies`] for a selection: step into a body's child only
/// when it contains the whole of `byte_range`. A selection spanning two
/// statements keeps the block, so a comment on it covers both rather than
/// the first one only.
fn descend_into_bodies_covering<'t>(
    mut node: Node<'t>,
    source: &[u8],
    byte_range: (usize, usize),
) -> Node<'t> {
    while is_body_node(node.kind()) {
        let mut cursor = node.walk();
        let next = node
            .named_children(&mut cursor)
            .find(|child| child.start_byte() <= byte_range.0 && child.end_byte() >= byte_range.1);
        let Some(child) = next else { break };
        node = child;
        if extract_semantic_info(node, source).is_some() {
            break;
        }
    }
    node
}

/// Generate a query for the node at `byte_range` that is unique *inside*
/// `scope`, with its structural path stopping below `scope`.
///
/// This is how anchored comments get their query: `scope` is the bookmark's
/// deepest landmark, and the comment is resolved later by running the query
/// rooted at that landmark ([`matcher::run_query_in`]). Because uniqueness only
/// has to hold inside the landmark, the queries stay short.
///
/// When no query for the selected node is unique inside `scope`, the query
/// is returned anyway for that same node: resolution breaks the tie by
/// content hash, so the anchor stays on what the user selected. Only when
/// another match has the very same text (so the hash can't tell them apart)
/// does the target widen to its parent, never past `scope`.
///
/// The returned `byte_range` is the node the query captures, which can be an
/// ancestor of the selection (a selected name lifts to its declaration).
///
/// Errors when `byte_range` is not inside `scope`.
pub fn generate_scoped_query(
    tree: &Tree,
    source: &[u8],
    byte_range: (usize, usize),
    scope: Node,
    language: &Language,
    profile: &Profile,
) -> Result<GeneratedQuery> {
    if byte_range.0 < scope.start_byte() || byte_range.1 > scope.end_byte() {
        return Err(Error::Input(format!(
            "range {}..{} is outside the scope node `{}` ({}..{})",
            byte_range.0,
            byte_range.1,
            scope.kind(),
            scope.start_byte(),
            scope.end_byte()
        )));
    }
    let ctx = QueryContext { source, language, profile, byte_range, root: tree.root_node(), tree };

    // A comma-trimmed member needs no ambiguity fallback here: the loop below
    // already widens a target whose look-alikes share its text.
    let tightest = find_tightest_node(&scope, source, byte_range)?;
    let first = tightest.member.unwrap_or(tightest.node);
    let mut target = descend_into_bodies_covering(first, source, byte_range);
    loop {
        let Some((query, matches)) = verified_scoped_query(target, &ctx, scope)? else {
            return Err(Error::Input(format!(
                "no query inside `{}` finds the selected `{}`",
                scope.kind(),
                target.kind()
            )));
        };
        // The query may capture an ancestor of the selection (a selected
        // name lifts to its declaration), so record the node it actually
        // captures: that is what resolution compares against.
        let captured =
            smallest_capture_of(&matches, target).expect("verified queries capture the target");
        // Only identical look-alikes defeat the content hash: widen to the
        // parent until the captured text is unique, or the scope is reached.
        let twins = matches.iter().filter(|m| m.node_text == captured.node_text).count();
        if twins <= 1 || target.id() == scope.id() {
            return Ok(GeneratedQuery {
                byte_range: captured.byte_range,
                ..scoped_result(target, query, source)
            });
        }
        match target.parent() {
            Some(parent) => target = parent,
            None => {
                return Ok(GeneratedQuery {
                    byte_range: captured.byte_range,
                    ..scoped_result(target, query, source)
                });
            }
        }
    }
}

/// The node `query` captures for `target`: `target` itself or the ancestor
/// whose range the smallest containing capture spans. `None` when the query
/// captures nothing containing `target`, or the capture is no node on its
/// ancestor chain.
fn captured_ancestor<'t>(
    target: Node<'t>,
    query: &str,
    ctx: &QueryContext<'t>,
) -> Option<Node<'t>> {
    let matches = matcher::run_query_in(query, ctx.root, ctx.source, ctx.language).ok()?;
    let (start, end) = smallest_capture_of(&matches, target)?.byte_range;
    let mut node = target;
    loop {
        if (node.start_byte(), node.end_byte()) == (start, end) {
            return Some(node);
        }
        node = node.parent()?;
    }
}

/// The match capturing the smallest node that contains `target`.
fn smallest_capture_of<'m>(
    matches: &'m [matcher::MatchResult],
    target: Node,
) -> Option<&'m matcher::MatchResult> {
    let (start, end) = (target.start_byte(), target.end_byte());
    matches
        .iter()
        .filter(|m| m.byte_range.0 <= start && m.byte_range.1 >= end)
        .min_by_key(|m| m.byte_range.1 - m.byte_range.0)
}

/// A query for `target` that, run inside `scope`, compiles and captures
/// `target` (or an ancestor of it), with its matches.
///
/// The structural queries come first, most specific to least: the
/// disambiguated path, then the same path without names. They read well and
/// survive edits, but the path builder can still produce a pattern that is
/// unique yet points elsewhere, or that the grammar rejects (a name placed
/// before a sibling it follows, a skipped wrapper node, a field a hidden rule
/// lends its parent). A comment saved with such a query is orphaned the moment
/// it is made, so each candidate is checked by running it. The last resort is
/// the bare node kind: it always finds the target, and resolution tells the
/// matches apart by content hash.
fn verified_scoped_query(
    target: Node,
    ctx: &QueryContext<'_>,
    scope: Node,
) -> Result<Option<(String, Vec<matcher::MatchResult>)>> {
    let structural = || build_structural_path(target, ctx.source, ctx.profile, None, Some(scope));
    let mut candidates = Vec::new();
    match disambiguate_query_in(target, ctx, Some(scope)) {
        // Possibly not unique: several nodes in the scope can look alike
        // (`helper(1); helper(2);` when the pattern checks the callee only).
        // Keep the selected node: resolution tells the matches apart by
        // content hash.
        Ok(best) => candidates.push(best.query),
        Err(Error::AmbiguousQuery(_)) => candidates.push(build_tier1_query(&structural())),
        // A query that fails to compile surfaces here as a tree-sitter error;
        // the simpler candidates below may still work.
        Err(Error::TreeSitter(e)) => {
            tracing::debug!(target: "codemark::query", error = %e, "disambiguated query failed");
        }
        Err(e) => return Err(e),
    }
    let mut unnamed = structural();
    for entry in &mut unnamed {
        entry.name_info = None;
        entry.semantic_info = None;
    }
    candidates.push(build_tier1_query(&unnamed));
    candidates.push(format!("({}) @target", target.kind()));

    for query in candidates {
        if query.is_empty() {
            continue;
        }
        match matcher::run_query_in(&query, scope, ctx.source, ctx.language) {
            Ok(matches) if smallest_capture_of(&matches, target).is_some() => {
                return Ok(Some((query, matches)));
            }
            Ok(matches) => tracing::debug!(
                target: "codemark::query",
                matches = matches.len(),
                %query,
                "candidate query misses the selected node; trying a simpler one"
            ),
            Err(e) => tracing::debug!(
                target: "codemark::query",
                error = %e,
                %query,
                "candidate query does not compile; trying a simpler one"
            ),
        }
    }
    Ok(None)
}

fn scoped_result(target: Node, query: String, source: &[u8]) -> GeneratedQuery {
    GeneratedQuery {
        query,
        target_node_type: target.kind().to_string(),
        target_name: extract_name_info(target, source)
            .map(|info| info.text)
            .or_else(|| extract_identifier_from_node(target, source)),
        byte_range: (target.start_byte(), target.end_byte()),
    }
}

/// The declaration a selection is about when it spans that declaration and
/// the lines attached before it: `#[cfg(unix)]` and the `fn` below it are
/// sibling nodes in Rust, so the smallest node covering both is the enclosing
/// file or block, and a bookmark on it would point at far more than was
/// selected.
///
/// Applies when the selection ends exactly where a landmark ends and every
/// other child it covers comes before that landmark and is an attached line
/// ([`is_attachment`]). Any other preceding code, like a statement, keeps the
/// selection on the enclosing node, so nothing selected is dropped.
fn attached_landmark<'t>(
    node: Node<'t>,
    source: &[u8],
    byte_range: (usize, usize),
    profile: &Profile,
) -> Option<Node<'t>> {
    let (start, end) = trimmed_range(source, byte_range);
    let mut cursor = node.walk();
    let covered: Vec<Node> = node
        .named_children(&mut cursor)
        .filter(|c| c.start_byte() < end && c.end_byte() > start)
        .collect();
    let (last, attached) = covered.split_last()?;
    (!attached.is_empty()
        && last.end_byte() == end
        && is_scope_landmark(*last, profile)
        && attached.iter().all(|c| is_attachment(*c) && !is_landmark_kind(c.kind(), profile)))
    .then_some(*last)
}

/// A node that annotates the declaration after it rather than doing anything
/// itself: a comment (a tree-sitter extra), or an attribute, decorator or
/// annotation, matched by the naming convention grammars share, as
/// `contains("identifier")` is for names.
fn is_attachment(node: Node) -> bool {
    node.is_extra()
        || ["attribute", "decorator", "annotation", "comment"]
            .iter()
            .any(|word| node.kind().contains(word))
}

/// `range` without surrounding whitespace.
fn trimmed_range(source: &[u8], (mut start, mut end): (usize, usize)) -> (usize, usize) {
    while start < end && source[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && source[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    (start, end)
}

/// Find the tightest meaningful node for a given byte range.
/// If it's a point range, find the deepest named node.
/// If it's a multi-byte range, find the smallest node covering it.
fn find_tightest_node<'a>(
    root: &Node<'a>,
    source: &[u8],
    byte_range: (usize, usize),
) -> Result<Tightest<'a>> {
    let mut start = byte_range.0;
    let mut end = byte_range.1;

    // Trim whitespace
    while start < end && (source[start] as char).is_whitespace() {
        start += 1;
    }
    while end > start && (source[end - 1] as char).is_whitespace() {
        end -= 1;
    }

    let node = node_for_trimmed_range(root, start, end)?;

    // A trailing separator comma. A list member — a JSON or object-literal
    // `pair`, a struct field — stops before its comma, which the grammar makes
    // a sibling token of the parent. Left in, it makes the selected line wider
    // than the member, so `"city": "Springfield",` resolved to the whole
    // enclosing object instead of the pair on that line. Only a real `,` token
    // counts; a comma that ends a string or comment is part of that node.
    //
    // The member is only a *preference*, returned alongside the wider node.
    // It is offered only when it can name itself — a nameless member (a PHP
    // `match` arm, an array element) is usually shaped like its neighbours —
    // and even a named one can repeat a sibling (`[x, x]`), so the caller
    // falls back to the wider node when the member's query is ambiguous.
    let mut member_end = end;
    if member_end > start
        && source[member_end - 1] == b','
        && root
            .descendant_for_byte_range(member_end - 1, member_end)
            .is_some_and(|n| n.kind() == ",")
    {
        member_end -= 1;
        while member_end > start && (source[member_end - 1] as char).is_whitespace() {
            member_end -= 1;
        }
        if member_end > start
            && let Ok(member) = node_for_trimmed_range(root, start, member_end)
            && member.id() != node.id()
            && extract_name_info(member, source).is_some()
        {
            return Ok(Tightest { node, member: Some(member) });
        }
    }
    Ok(Tightest { node, member: None })
}

/// What [`find_tightest_node`] resolved a selection to.
#[derive(Clone, Copy)]
struct Tightest<'a> {
    /// The smallest node covering the whole selection.
    node: Node<'a>,
    /// A named list member inside `node` that the selection covers but for its
    /// trailing separator comma. Preferred when its query is unique.
    member: Option<Node<'a>>,
}

/// [`find_tightest_node`] for a range already trimmed of surrounding
/// whitespace.
fn node_for_trimmed_range<'a>(root: &Node<'a>, start: usize, end: usize) -> Result<Node<'a>> {
    if start == end {
        // Point range: pick the deepest named node at this position
        let mut node = root
            .descendant_for_byte_range(start, start)
            .ok_or_else(|| Error::TreeSitter("no node found at position".into()))?;

        // If the node is very large (e.g. it includes trailing whitespace),
        // try to find a tighter child that also contains the point.
        while let Some(tighter_child) = find_tighter_child(node, start) {
            node = tighter_child;
        }

        // Walk up to the nearest named node if we hit an anonymous one
        while !node.is_named() {
            if let Some(parent) = node.parent() {
                node = parent;
            } else {
                break;
            }
        }
        Ok(node)
    } else {
        // Range: pick the smallest node covering it
        let mut node = root
            .descendant_for_byte_range(start, end)
            .ok_or_else(|| Error::TreeSitter("no node found at byte range".into()))?;

        // Walk up to the nearest named node if we hit an anonymous one
        while !node.is_named() {
            if let Some(parent) = node.parent() {
                node = parent;
            } else {
                break;
            }
        }
        Ok(node)
    }
}

/// Helper to find a smaller child node that still contains the point.
fn find_tighter_child(node: Node, point: usize) -> Option<Node> {
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if child.start_byte() <= point && child.end_byte() > point {
                return Some(child);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    None
}

const DECLARATION_TYPES: &[&str] = &[
    // Common / Shared types
    "class_declaration",
    "interface_declaration",
    "enum_declaration",
    "method_declaration",
    "constructor_declaration",
    "property_declaration",
    "type_alias_declaration",
    // Swift
    "function_declaration",
    "protocol_declaration",
    "init_declaration",
    "deinit_declaration",
    "subscript_declaration",
    "enum_entry",
    "protocol_function_declaration",
    // Rust
    "function_item",
    "struct_item",
    "enum_item",
    "trait_item",
    "impl_item",
    "type_item",
    "const_item",
    "static_item",
    "mod_item",
    "macro_definition",
    // TypeScript
    "method_definition",
    "lexical_declaration",
    "export_statement",
    // Python
    "function_definition",
    "class_definition",
    "decorated_definition",
    // Go
    "type_declaration",
    "type_spec",
    "var_declaration",
    // Java (shared above)
    // C#
    "namespace_declaration",
    "record_declaration",
    "struct_declaration",
    "method_elem",
    // Dart
    "function_signature",
    "initialized_identifier",
    "enum_constant",
];

/// Whether `node_kind` should be treated as a structural landmark for query
/// anchoring.
///
/// Consults the language [`Profile::landmark_kinds`] first so dynamic (WASM)
/// grammars honor their manifest, then falls back to the built-in
/// [`DECLARATION_TYPES`] union. For static languages the profile's
/// `landmark_kinds` mirrors the historical per-language subset, and the union
/// fallback preserves exact pre-refactor behavior for any kind the profile
/// omits.
fn is_landmark_kind(node_kind: &str, profile: &Profile) -> bool {
    profile.landmark_kinds.iter().any(|k| k == node_kind) || DECLARATION_TYPES.contains(&node_kind)
}

/// Map tree-sitter node types to breadcrumb category tags for @sticky captures.
/// Returns the category name (e.g., "class", "function", "method") for landmark nodes.
fn get_sticky_tag(node_kind: &str) -> Option<&'static str> {
    match node_kind {
        // Classes / Structs / Interfaces
        "class_declaration" | "struct_declaration" | "interface_declaration" => Some("class"),
        "impl_item" | "trait_item" => Some("impl"),

        // Functions / Methods
        "function_declaration" | "function_item" | "function_definition" => Some("function"),
        "method_definition" | "method_declaration" => Some("method"),

        // Modules / Namespaces
        "mod_item" => Some("module"),
        "namespace_declaration" => Some("namespace"),

        // Protocols / Traits
        "protocol_declaration" => Some("protocol"),

        // Enums
        "enum_declaration" | "enum_item" => Some("enum"),

        // Types
        "type_declaration" | "type_alias_declaration" | "type_spec" => Some("type"),

        _ => None,
    }
}

/// Whether `node` is a landmark a comment scope can stop at: a landmark kind
/// for this profile that is not a local declaration inside a function body.
/// The same test the path builder uses to mark `is_landmark` entries.
pub(crate) fn is_scope_landmark(node: Node, profile: &Profile) -> bool {
    is_landmark_kind(node.kind(), profile) && !is_local_declaration(node)
}

/// Check if a declaration node is likely a local variable/constant.
fn is_local_declaration(node: Node) -> bool {
    let kind = node.kind();
    if kind != "property_declaration"
        && kind != "variable_declaration"
        && kind != "lexical_declaration"
    {
        return false;
    }

    // Check ancestors: if we're inside a function or closure, it's local
    let mut current = node;
    while let Some(parent) = current.parent() {
        let pk = parent.kind();
        if pk.contains("function")
            || pk.contains("method")
            || pk.contains("lambda")
            || pk == "closure_expression"
        {
            return true;
        }
        if is_root_node(pk) {
            break;
        }
        current = parent;
    }
    false
}

fn build_base_query(
    node: Node,
    _name: Option<&str>,
    semantic_info: Option<SemanticInfo>,
    source: &[u8],
    profile: &Profile,
) -> Result<String> {
    // We leverage the structural path logic for a single node to ensure consistency
    let entry = PathEntry {
        node_type: node.kind().to_string(),
        name_info: extract_name_info(node, source),
        semantic_info,
        is_landmark: is_landmark_kind(node.kind(), profile) && !is_local_declaration(node),
        sticky_tag: get_sticky_tag(node.kind()).map(|s| s.to_string()),
        // A single-entry path nests no child, so nothing can be mis-ordered.
        name_after_child: false,
        byte_range: (node.start_byte(), node.end_byte()),
        extras: Vec::new(),
        negated: Vec::new(),
        layout: None,
    };

    let path = vec![entry];
    Ok(build_tier1_query(&path))
}

/// The best query [`disambiguate_query_in`] found for a target, with what it
/// matches.
#[derive(Debug)]
struct Disambiguated {
    query: String,
    /// Every match of `query`.
    matches: Vec<matcher::MatchResult>,
    /// The range of the match that is the target, when one is.
    captured: Option<(usize, usize)>,
}

impl Disambiguated {
    fn is_unique(&self) -> bool {
        self.matches.len() == 1 && self.captured.is_some()
    }
}

/// Accept a disambiguated query for `target`, or explain why there is none.
///
/// A unique query is accepted as is. Several matches are accepted too when the
/// target's content hash differs from every other match's: resolution picks
/// among matches by content hash, so the bookmark still lands on the right
/// node, though an edit to the target can lose it. Callers see this from the
/// match count and should warn about it.
///
/// When the look-alikes' text is identical, nothing can tell them apart, and
/// the error names their lines.
fn accept_or_explain(target: Node, best: Disambiguated, ctx: &QueryContext<'_>) -> Result<String> {
    if best.is_unique() {
        return Ok(best.query);
    }
    let captured = best.captured;
    let line = |m: &matcher::MatchResult| m.start_point.0 + 1;
    let Some(captured) = captured else {
        return Err(Error::AmbiguousQuery(format!(
            "no generated query finds the selected `{}` at {} (best attempt matched {} other \
             node{}). Try selecting a more specific range, or write the query yourself \
             (`--query`).",
            target.kind(),
            lines_of(target),
            best.matches.len(),
            if best.matches.len() == 1 { "" } else { "s" }
        )));
    };
    let hash = |text: &str| crate::engine::hash::content_hash(text);
    let target_hash = hash(&node_text_range(captured, ctx.source));
    let twins: Vec<_> = best
        .matches
        .iter()
        .filter(|m| m.byte_range != captured && hash(&m.node_text) == target_hash)
        .collect();
    if twins.is_empty() {
        tracing::debug!(
            target: "codemark::query",
            matches = best.matches.len(),
            query = %best.query,
            "no unique query; falling back on the content hash"
        );
        return Ok(best.query);
    }
    let lines: Vec<String> = twins.iter().map(|m| line(m).to_string()).collect();
    let all: Vec<String> = best.matches.iter().map(|m| line(m).to_string()).collect();
    Err(Error::AmbiguousQuery(format!(
        "the selected `{}` at line {} is identical to the code at line{} {}, so no query can \
         tell them apart (the best query matches {} nodes, at lines {}). Select a larger range \
         that includes something unique, or write the query yourself (`--query`).",
        target.kind(),
        crate::query::classify::line_of(ctx.source, captured.0),
        if lines.len() == 1 { "" } else { "s" },
        lines.join(", "),
        best.matches.len(),
        all.join(", ")
    )))
}

/// `line N` or `lines N-M` for `node`, 1-based.
fn lines_of(node: Node) -> String {
    let (first, last) = (node.start_position().row + 1, node.end_position().row + 1);
    if first == last { format!("line {first}") } else { format!("lines {first}-{last}") }
}

fn node_text_range(range: (usize, usize), source: &[u8]) -> String {
    String::from_utf8_lossy(&source[range.0..range.1]).into_owned()
}

/// Helper to ensure a query is unique and anchored by walking up parents.
fn disambiguate_query(target_node: Node, ctx: &QueryContext<'_>) -> Result<Disambiguated> {
    disambiguate_query_in(target_node, ctx, None)
}

/// [`disambiguate_query`], optionally confined to the subtree at `scope`.
///
/// With a scope the path stops below it and uniqueness is measured inside it
/// only. The named-landmark requirement is dropped too: the scope node is
/// the anchor, so the query needs no landmark of its own.
///
/// Returns the most specific query that finds the target, unique or not; the
/// caller decides whether several matches are acceptable. A query that is
/// unique but finds some *other* node is never returned: that would be a
/// bookmark silently pointing at the wrong code. Errors with
/// [`Error::AmbiguousQuery`] when no query finds the target at all.
fn disambiguate_query_in(
    target_node: Node,
    ctx: &QueryContext<'_>,
    scope: Option<Node>,
) -> Result<Disambiguated> {
    // Scoped to this call so the memoized answers cannot outlive the grammar
    // they were measured against. See [`FieldProbe`].
    let probe = FieldProbe::new(ctx.language);
    let mut path = build_structural_path(target_node, ctx.source, ctx.profile, Some(&probe), scope);
    let search_root = scope.unwrap_or(ctx.root);
    let run = |q: &str| -> Result<Vec<matcher::MatchResult>> {
        matcher::run_query_in(q, search_root, ctx.source, ctx.language)
    };
    // The path may start at the target's parent: a selected name lifts to the
    // node it names. That parent is the one other node that counts as found.
    let start = path_start(target_node, ctx.source, Some(&probe));
    let target_ranges = [target_node, start].map(|n| (n.start_byte(), n.end_byte()));
    let attempt = |query: String, matches: Vec<matcher::MatchResult>| {
        let captured = matches.iter().map(|m| m.byte_range).find(|r| target_ranges.contains(r));
        Disambiguated { query, matches, captured }
    };

    if path.is_empty() {
        // Fallback to simple base query if no path can be built
        let name = extract_name_info(target_node, ctx.source)
            .map(|info| info.text)
            .or_else(|| extract_identifier_from_node(target_node, ctx.source));
        let semantic_info = extract_semantic_info(target_node, ctx.source);
        let query =
            build_base_query(target_node, name.as_deref(), semantic_info, ctx.source, ctx.profile)?;
        let matches = run(&query)?;
        return Ok(attempt(query, matches));
    }

    // First, clear all names in the path to start with a pure structural query
    // We preserve the target node's semantic info to keep the query specific
    let target_semantic_info = path.last().and_then(|e| e.semantic_info.clone());
    let mut names = Vec::new();
    for entry in &mut path {
        names.push(entry.name_info.take());
        entry.semantic_info = None;
    }

    let depth = path.len();

    // Strategy: find the minimum set of names needed to make the full structural path unique.
    // We always include the full path for maximum stability.

    // 1. Try with only the target node named (if it has a name)
    let mut current_path = path.clone();
    for (i, entry) in current_path.iter_mut().enumerate() {
        if i < depth - 1 {
            entry.name_info = None;
            entry.semantic_info = None;
        } else {
            entry.name_info = names[depth - 1].clone();
            entry.semantic_info = target_semantic_info.clone();
        }
    }

    // Landmark requirement check: at least one NAMED landmark ancestor
    let has_named_landmark = |p: &[PathEntry]| {
        p.iter().enumerate().any(|(i, e)| i < p.len() - 1 && e.is_landmark && e.name_info.is_some())
    };

    let query = build_tier1_query(&current_path);
    let first = attempt(query.clone(), run(&query)?);
    if first.is_unique() && (scope.is_some() || has_named_landmark(&current_path) || depth == 1) {
        return Ok(first);
    }

    // 2. Progressively add names to landmarks from target upwards
    for i in (0..depth - 1).rev() {
        if path[i].is_landmark {
            current_path[i].name_info = names[i].clone();
            let query = build_tier1_query(&current_path);
            let found = attempt(query.clone(), run(&query)?);
            if found.is_unique() {
                return Ok(found);
            }
        }
    }

    // 3. If still not unique, add all names. Names only ever narrow a
    //    pattern, so this is the most specific candidate yet.
    for i in (0..depth - 1).rev() {
        current_path[i].name_info = names[i].clone();
    }
    let query = build_tier1_query(&current_path);
    let mut named = attempt(query.clone(), run(&query)?);
    if named.is_unique() {
        return Ok(named);
    }

    // 3b. Names are not enough: look for what else tells the target apart.
    if named.captured.is_some() {
        named = discriminate(&mut current_path, &names, named, ctx, &probe, &|q| {
            Ok(attempt(q.to_string(), run(q)?))
        });
        if named.is_unique() {
            return Ok(named);
        }
    }

    // 4. The unnamed path. It can only match more than the named one, so it
    //    is tried for the case where a name stops the target matching at all.
    let query = build_tier1_query(&path);
    let unnamed = attempt(query.clone(), run(&query)?);
    if unnamed.is_unique() {
        return Ok(unnamed);
    }

    // Keep the best attempt: the fewest matches that still include the
    // target. The caller decides whether several matches are acceptable.
    if named.captured.is_some() {
        return Ok(named);
    }
    if unnamed.captured.is_some() {
        return Ok(unnamed);
    }
    Err(Error::AmbiguousQuery(format!(
        "no generated query finds the selected `{}` at {} (the most specific query \
             matched {} other node{}). Try selecting a more specific range, or write the query \
             yourself (`--query`).",
        target_node.kind(),
        lines_of(target_node),
        named.matches.len(),
        if named.matches.len() == 1 { "" } else { "s" }
    )))
}

/// Stands in for a discriminator's capture name until [`discriminate`] keeps
/// it and numbers it.
const CAPTURE_PLACEHOLDER: &str = "__discriminator__";

/// How many candidate constraints [`discriminate`] may try per target. Each
/// try runs a query over the whole file.
const MAX_DISCRIMINATOR_TRIES: usize = 64;

/// A candidate constraint for one path entry.
enum Discriminator {
    /// A child pattern, with the `(child key, text)` pairs it asserts (see
    /// [`child_key`]).
    Extra(Extra, Vec<(String, String)>),
    Negated(String),
}

/// What a look-alike has that a [`Discriminator`] could test for: the fields
/// it fills and the token texts of its signature (children other than
/// bodies, like [`discriminators_for`] reads them).
struct Signature {
    fields: Vec<&'static str>,
    /// `(child key, token text)` pairs.
    texts: std::collections::HashSet<(String, String)>,
}

impl Signature {
    fn of(node: Node, source: &[u8]) -> Self {
        let mut fields = Vec::new();
        let mut texts = std::collections::HashSet::new();
        let mut cursor = node.walk();
        for (index, child) in node.children(&mut cursor).enumerate() {
            let field = u32::try_from(index).ok().and_then(|i| node.field_name_for_child(i));
            fields.extend(field);
            let key = child_key(child, field);
            if !child.is_named() {
                texts.insert((key, node_text(child, source)));
            } else if !is_body_node(child.kind()) && field != Some("body") {
                texts.extend(
                    named_leaves(child, 64)
                        .into_iter()
                        .map(|l| (key.clone(), node_text(l, source))),
                );
            }
        }
        Signature { fields, texts }
    }

    /// Whether this look-alike satisfies `candidate` too, so it can't be what
    /// tells the target apart from it.
    fn has(&self, candidate: &Discriminator) -> bool {
        match candidate {
            Discriminator::Extra(_, texts) => texts.iter().all(|t| self.texts.contains(t)),
            Discriminator::Negated(field) => !self.fields.contains(&field.as_str()),
        }
    }
}

/// Which child a discriminator tests: its field, else its kind. A parameter
/// typed `String` must not be mistaken for a return type `String`.
fn child_key(child: Node, field: Option<&str>) -> String {
    match field {
        Some(field) => format!("{field}:"),
        None if child.is_named() => child.kind().to_string(),
        None => String::new(),
    }
}

/// How many parent steps lead from `node` up to `ancestor`.
fn ancestor_distance(node: Node, ancestor: Node) -> usize {
    let mut steps = 0;
    let mut n = node;
    while n.id() != ancestor.id() {
        match n.parent() {
            Some(parent) => n = parent,
            None => break,
        }
        steps += 1;
    }
    steps
}

/// The ancestor of look-alike `node` that corresponds to a path entry of
/// `kind` `steps` above the target. Wrappers can shift it by a level or two.
fn counterpart<'t>(node: Node<'t>, steps: usize, kind: &str) -> Option<Node<'t>> {
    let mut n = node;
    for _ in 0..steps {
        n = n.parent()?;
    }
    for _ in 0..3 {
        if n.kind() == kind {
            return Some(n);
        }
        n = n.parent()?;
    }
    None
}

/// Narrow `path` with constraints beyond names until it matches only the
/// target, keeping each constraint that removes look-alikes.
///
/// Names leave look-alikes when the difference lives elsewhere: the `trait` of
/// an `impl` block, a Go receiver's type, an overload's parameter types, a
/// `get` keyword, a Swift extension's conformance. None of that is special-
/// cased here. The candidates come from the actual nodes on the path, read
/// through the grammar's own fields ([`discriminators_for`]), and each is kept
/// only if running the query shows it helps. That keeps the code grammar-blind
/// and the query as short as the difference allows.
///
/// Landmark entries (declarations) are tried first, from the target upward,
/// then the rest. A difference in a declaration's signature (a parameter
/// type, a trait) survives edits; one in a statement's contents (a literal)
/// breaks when that statement is edited, so a statement inside one of two
/// overloads is told apart by the overload, not by its own text.
fn discriminate(
    path: &mut [PathEntry],
    names: &[Option<NameInfo>],
    mut best: Disambiguated,
    ctx: &QueryContext<'_>,
    probe: &FieldProbe<'_>,
    try_query: &dyn Fn(&str) -> Result<Disambiguated>,
) -> Disambiguated {
    let mut tries = 0;
    // Captures are numbered only as constraints are kept, so the query does
    // not depend on how many candidates were tried before them.
    let mut kept = 0;
    let Some(last) = path.last() else { return best };
    let Some(target) = node_at(ctx.root, last.byte_range, &last.node_type) else { return best };
    // The other nodes the query matches. A candidate is worth trying only if
    // it is absent from at least one of them, which is checked against the
    // tree before paying for a query compile.
    let lookalikes: Vec<Node> = best
        .matches
        .iter()
        .filter(|m| Some(m.byte_range) != best.captured)
        .filter_map(|m| node_at(ctx.root, m.byte_range, &last.node_type))
        .collect();

    let order: Vec<usize> = (0..path.len())
        .rev()
        .filter(|&i| path[i].is_landmark)
        .chain((0..path.len()).rev().filter(|&i| !path[i].is_landmark))
        .collect();
    for i in order {
        if is_body_node(&path[i].node_type) {
            continue;
        }
        let Some(node) = node_at(ctx.root, path[i].byte_range, &path[i].node_type) else {
            continue;
        };
        // Each look-alike's node at this level: as far above it as `node` is
        // above the target.
        let steps = ancestor_distance(target, node);
        let counterparts: Vec<Signature> = lookalikes
            .iter()
            .filter_map(|l| counterpart(*l, steps, node.kind()))
            .map(|c| Signature::of(c, ctx.source))
            .collect();
        if counterparts.is_empty() {
            continue;
        }
        // The direct child of `node` the path descends through.
        let child_on_path = path.get(i + 1).and_then(|next| {
            let mut n = node_at(ctx.root, next.byte_range, &next.node_type)?;
            while n.parent()?.id() != node.id() {
                n = n.parent()?;
            }
            Some(n)
        });
        let name_node = names[i]
            .as_ref()
            .filter(|_| path[i].name_info.is_some())
            .and_then(|info| locate_name_node(node, info, Some(probe)));
        let skip: Vec<usize> =
            [child_on_path, name_node].into_iter().flatten().map(|n| n.id()).collect();

        let lookalike_fields: Vec<&'static str> =
            counterparts.iter().flat_map(|sig| sig.fields.iter().copied()).collect();
        let candidates = discriminators_for(node, &skip, &lookalike_fields, ctx.source, probe)
            .into_iter()
            .filter(|c| {
                // A combined candidate is ordered and the signature check is
                // not (`Trait<u8, u16>` and `Trait<u16, u8>` hold the same
                // texts), so only running it can tell.
                matches!(c, Discriminator::Extra(_, texts) if texts.len() > 1)
                    || counterparts.iter().any(|sig| !sig.has(c))
            });
        for candidate in candidates {
            if tries == MAX_DISCRIMINATOR_TRIES {
                return best;
            }
            tries += 1;
            let mut trial = path.to_vec();
            let entry = &mut trial[i];
            entry.layout.get_or_insert_with(|| {
                (
                    name_node.map(|n| child_index(node, n)),
                    child_on_path.map(|n| child_index(node, n)),
                )
            });
            match candidate {
                Discriminator::Extra(mut extra, _) => {
                    extra.captures =
                        (0..extra.texts.len()).map(|k| format!("d{}", kept + k)).collect();
                    for (k, name) in extra.captures.iter().enumerate() {
                        let at = format!("@{}", placeholder(k));
                        let named = format!("@{name}");
                        extra.pattern = extra.pattern.replace(&at, &named);
                        extra.positional =
                            extra.positional.as_deref().map(|p| p.replace(&at, &named));
                    }
                    // A child is one pattern: a combined candidate replaces
                    // a single-leaf one kept on the same child, since two
                    // patterns would ask for two such children.
                    entry.extras.retain(|e| e.index != extra.index);
                    entry.extras.push(extra);
                }
                Discriminator::Negated(field) => entry.negated.push(field),
            }
            let query = build_tier1_query(&trial);
            // A candidate the grammar rejects is simply not used.
            let found = match try_query(&query) {
                Ok(found) => found,
                // The compiler can reject a field for one child kind while
                // accepting it for another (Swift's `parameter` names its type
                // `name:`, yet `(parameter name: (user_type))` is impossible).
                // Retry without field labels; a candidate still rejected is
                // simply not used.
                Err(_) => {
                    // The retry is a query run too, so it spends a try.
                    if tries == MAX_DISCRIMINATOR_TRIES {
                        return best;
                    }
                    tries += 1;
                    let Some(extra) = trial[i].extras.last_mut() else { continue };
                    let Some(positional) = extra.positional.take() else { continue };
                    extra.pattern = positional;
                    match try_query(&build_tier1_query(&trial)) {
                        Ok(found) => found,
                        Err(_) => continue,
                    }
                }
            };
            if found.captured.is_some() && found.matches.len() < best.matches.len() {
                tracing::debug!(
                    target: "codemark::query",
                    entry = %trial[i].node_type,
                    matches = found.matches.len(),
                    "discriminator narrows the query"
                );
                kept += trial[i].extras.last().map_or(0, |e| e.captures.len());
                path.clone_from_slice(&trial);
                best = found;
                if best.is_unique() {
                    return best;
                }
            }
        }
    }
    best
}

/// Constraints that could tell `node` apart from nodes shaped like it, in
/// child order: a leaf of each small child (through its field when it has
/// one), each keyword token, then each field a look-alike fills but this
/// node lacks.
///
/// `skip` holds children already constrained: the name, and the child the
/// path descends through. Bodies are skipped too: a discriminator should come
/// from a declaration's signature, which edits to its body leave alone.
fn discriminators_for(
    node: Node,
    skip: &[usize],
    lookalike_fields: &[&'static str],
    source: &[u8],
    probe: &FieldProbe<'_>,
) -> Vec<Discriminator> {
    const MAX_LEAVES_PER_CHILD: usize = 6;
    const MAX_CHILD_BYTES: usize = 160;
    const MAX_LEAF_BYTES: usize = 80;

    let mut out = Vec::new();
    let mut cursor = node.walk();
    let children: Vec<Node> = node.children(&mut cursor).collect();
    let mut present_fields = Vec::new();
    for (index, child) in children.iter().enumerate() {
        let field = u32::try_from(index).ok().and_then(|i| node.field_name_for_child(i));
        if let Some(field) = field {
            present_fields.push(field);
        }
        if skip.contains(&child.id()) {
            continue;
        }
        let text = node_text(*child, source);
        if !child.is_named() {
            // A keyword (`get`, `static`), not punctuation.
            if text.len() >= 2 && text.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_') {
                out.push(Discriminator::Extra(
                    Extra {
                        index,
                        pattern: format!("\"{}\"", escape_query_text(&text)),
                        positional: None,
                        texts: Vec::new(),
                        captures: Vec::new(),
                    },
                    vec![(String::new(), text)],
                ));
            }
            continue;
        }
        if is_body_node(child.kind())
            || field == Some("body")
            || (text.contains('\n') && text.len() > MAX_CHILD_BYTES)
        {
            continue;
        }
        let raw_field = field;
        let field = field.filter(|f| probe.field_is_queryable(node.kind(), f));
        // A leaf under a `name` field is usually a local (a parameter's or
        // receiver's variable name), so it goes last: types and argument
        // labels are the signature and survive a rename.
        let mut leaves = named_leaves(*child, MAX_LEAVES_PER_CHILD);
        leaves.sort_by_key(|leaf| {
            leaf.parent().and_then(|p| own_field(p, *leaf)) == Some("name")
                && leaf.id() != child.id()
        });
        let leaves: Vec<Node> = leaves
            .into_iter()
            .filter(|leaf| {
                let text = node_text(*leaf, source);
                !text.is_empty() && !text.contains('\n') && text.len() <= MAX_LEAF_BYTES
            })
            .collect();
        let key = child_key(*child, raw_field);
        let candidate = |chosen: &[Node]| {
            let render = |positional: bool| {
                let subtree = leaf_subtree(*child, chosen, probe, positional);
                match field {
                    Some(f) if !positional => format!("{f}: {subtree}"),
                    _ => subtree,
                }
            };
            let (pattern, positional) = (render(false), render(true));
            let texts: Vec<String> = chosen.iter().map(|l| node_text(*l, source)).collect();
            Discriminator::Extra(
                Extra {
                    index,
                    positional: (positional != pattern).then_some(positional),
                    pattern,
                    captures: Vec::new(),
                    texts: texts.clone(),
                },
                texts.into_iter().map(|t| (key.clone(), t)).collect(),
            )
        };
        for leaf in &leaves {
            out.push(candidate(std::slice::from_ref(leaf)));
        }
        // All of them at once, for look-alikes that differ in two places of
        // one child (`Trait<u8, u16>` vs `Trait<u8, u32>` vs `Trait<u64, u16>`):
        // each single leaf leaves a look-alike, and two single-leaf patterns
        // would ask for two such children.
        if leaves.len() > 1 {
            let mut in_order = leaves.clone();
            in_order.sort_by_key(|l| l.start_byte());
            out.push(candidate(&in_order));
        }
    }

    // Fields a look-alike fills and this node lacks: `!trait` tells an
    // inherent `impl` from the trait impls of the same type.
    for field in lookalike_fields {
        if !present_fields.contains(field)
            && !out.iter().any(|d| matches!(d, Discriminator::Negated(f) if f == field))
            && probe.field_is_queryable(node.kind(), field)
        {
            out.push(Discriminator::Negated((*field).to_string()));
        }
    }
    out
}

/// `node`'s pattern constrained down to each of `leaves` (its descendants,
/// or itself), each leaf captured as [`placeholder`] `k` in `leaves` order.
/// Branches are kept in child order and, unless `positional`, labelled with
/// the field each hop fills.
fn leaf_subtree(node: Node, leaves: &[Node], probe: &FieldProbe<'_>, positional: bool) -> String {
    if let Some(k) = leaves.iter().position(|l| l.id() == node.id()) {
        return format!("({}) @{}", node.kind(), placeholder(k));
    }
    let contains = |n: Node| {
        leaves.iter().any(|l| l.start_byte() >= n.start_byte() && l.end_byte() <= n.end_byte())
    };
    let mut cursor = node.walk();
    let parts: Vec<String> = node
        .named_children(&mut cursor)
        .filter(|c| contains(*c))
        .map(|c| {
            let inner = leaf_subtree(c, leaves, probe, positional);
            match own_field(node, c)
                .filter(|f| !positional && probe.field_is_queryable(node.kind(), f))
            {
                Some(f) => format!("{f}: {inner}"),
                None => inner,
            }
        })
        .collect();
    format!("({} {})", node.kind(), parts.join(" "))
}

/// Up to `limit` named nodes without named children under `node` (itself,
/// when it has none), in document order.
fn named_leaves(node: Node, limit: usize) -> Vec<Node> {
    let mut out = Vec::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if out.len() == limit {
            break;
        }
        if n.named_child_count() == 0 {
            out.push(n);
            continue;
        }
        let mut cursor = n.walk();
        let children: Vec<Node> = n.named_children(&mut cursor).collect();
        stack.extend(children.into_iter().rev());
    }
    out
}

/// The field `child` fills in `parent`, if any.
fn own_field<'a>(parent: Node<'a>, child: Node) -> Option<&'static str> {
    let index = child_index(parent, child);
    u32::try_from(index).ok().and_then(|i| parent.field_name_for_child(i))
}

/// `child`'s index among all of `parent`'s children.
fn child_index(parent: Node, child: Node) -> usize {
    let mut cursor = parent.walk();
    parent.children(&mut cursor).position(|c| c.id() == child.id()).unwrap_or(usize::MAX)
}

/// The node of `kind` spanning exactly `range`.
fn node_at<'t>(root: Node<'t>, range: (usize, usize), kind: &str) -> Option<Node<'t>> {
    let mut node = root.descendant_for_byte_range(range.0, range.1)?;
    loop {
        if (node.start_byte(), node.end_byte()) != range {
            return None;
        }
        if node.kind() == kind {
            return Some(node);
        }
        node = node.parent()?;
    }
}

/// Given a specific AST node, generate a tree-sitter query for it.
pub fn generate_query_for_node(
    tree: &Tree,
    node: Node,
    source: &[u8],
    language: &Language,
    profile: &Profile,
) -> Result<GeneratedQuery> {
    generate_query(tree, source, (node.start_byte(), node.end_byte()), language, profile)
}

/// Build the structural path from the target node up to (but not including) the root.
/// Body nodes (class_body, etc.) are included to ensure the query nesting matches the AST.
/// Wrapper nodes (export_statement, decorated_definition) are skipped — they don't have
/// queryable name fields.
///
/// `stop_at` confines the path to a subtree: the ascent stops below that node,
/// so the outermost pattern is one of its descendants and the query can be run
/// rooted at it ([`matcher::run_query_in`]). When the target *is* `stop_at`,
/// the path is that single node. `None` walks up to the root as before.
fn build_structural_path(
    target: Node,
    source: &[u8],
    profile: &Profile,
    probe: Option<&FieldProbe<'_>>,
    stop_at: Option<Node>,
) -> Vec<PathEntry> {
    if std::env::var("CODEMARK_DEBUG_QUERY").is_ok() {
        eprintln!(
            "DEBUG: build_structural_path: target={} at {:?}",
            target.kind(),
            target.byte_range()
        );
    }
    let mut path = Vec::new();
    let mut current = path_start(target, source, probe);

    let mut is_first = true;
    // The node the previous iteration emitted, i.e. the child this entry will
    // nest in the query. `None` for the target itself, which has no child.
    let mut child_on_path: Option<Node> = None;
    loop {
        // A wrapper (`decorated_definition`, `export_statement`) is skipped
        // when nothing encloses it in the query: the pattern below it then
        // matches at any depth. Under an enclosing pattern it must stay, or
        // `(block (function_definition))` asks for a direct child the tree
        // never has, and a decorated method can't be found at all. It stays
        // when it is the target too, rather than capturing its parent.
        let wrapper = is_wrapper_node(current.kind());
        let enclosed = current.parent().is_some_and(|parent| {
            !is_root_node(parent.kind()) && !stop_at.is_some_and(|stop| stop.id() == parent.id())
        }) && !stop_at.is_some_and(|stop| stop.id() == current.id());
        if !wrapper || is_first || enclosed {
            let is_target_node = is_first;
            is_first = false;
            // A wrapper on the way to the target is named by that target's
            // own entry; naming it here too would demand its one inner
            // declaration twice.
            let mut name_info = if is_body_node(current.kind()) || (wrapper && !is_target_node) {
                None
            } else {
                // The target is on the path below `current`, so any
                // intermediate containing it is already its own entry.
                extract_name_info_toward(current, source, Some(target), probe)
            };
            // Drop the name when it *is* the child the path descends into: the
            // nested pattern already constrains that subtree, so naming it here
            // asks for the same single child twice. Lua's
            // `function_declaration` names a `dot_index_expression` that the
            // path also walks through on the way to `M.compute`.
            //
            // Only for a field-named child. A *recovered* name (`field: None`)
            // renders as `(function_signature (identifier) @n)`, which reaches
            // one level deeper than the path child's own pattern and so is not
            // a duplicate — dropping it would strip the predicate that tells
            // six Dart methods apart. A field-named name with inner hops, like
            // a pair's key, is still the field child itself and is dropped.
            if let Some(ref info) = name_info
                && info.field.is_some()
                && let Some(child) = child_on_path
                && locate_name_node(current, info, probe).is_some_and(|n| n.id() == child.id())
            {
                name_info = None;
            }
            let entry = PathEntry {
                node_type: current.kind().to_string(),
                name_after_child: name_follows_child(
                    current,
                    name_info.as_ref(),
                    child_on_path,
                    probe,
                ),
                name_info,
                semantic_info: if is_target_node {
                    extract_semantic_info(current, source)
                } else {
                    None
                },
                is_landmark: is_landmark_kind(current.kind(), profile)
                    && !is_local_declaration(current),
                sticky_tag: get_sticky_tag(current.kind()).map(|s| s.to_string()),
                byte_range: (current.start_byte(), current.end_byte()),
                extras: Vec::new(),
                negated: Vec::new(),
                layout: None,
            };
            child_on_path = Some(current);
            if std::env::var("CODEMARK_DEBUG_QUERY").is_ok() {
                eprintln!(
                    "DEBUG:   entry={} has_name={} is_landmark={}",
                    entry.node_type,
                    entry.name_info.is_some(),
                    entry.is_landmark
                );
            }
            path.push(entry);
        }

        if stop_at.is_some_and(|stop| stop.id() == current.id()) {
            break;
        }
        match current.parent() {
            Some(parent)
                if !is_root_node(parent.kind())
                    && !stop_at.is_some_and(|stop| stop.id() == parent.id()) =>
            {
                current = parent;
            }
            _ => break,
        }
    }

    path.reverse(); // outermost first
    path
}

/// The node a structural path for `target` captures: `target`, or its parent
/// when `target` is the name that parent is known by.
///
/// Starting from the parent avoids "Impossible pattern" errors where the query
/// expects two different children for the same node.
///
/// Asks the extractor which child it would name rather than looking only at
/// a `name` field: Rust's `impl_item` names itself through `type`, so
/// bookmarking the `Claims` in `impl Claims` produced
/// `(impl_item type: (type_identifier) @n ((type_identifier) @target ...))`
/// — the same single child demanded twice.
fn path_start<'t>(target: Node<'t>, source: &[u8], probe: Option<&FieldProbe<'_>>) -> Node<'t> {
    if let Some(parent) = target.parent()
        && let Some(info) = extract_name_info(parent, source)
        // Only a *field-named* child is a true duplicate. A recovered name
        // (`field: None`) renders as `(intermediate (identifier) @n)`, which
        // reaches a level deeper than the lifted node would, so lifting there
        // discards the predicate rather than de-duplicating it.
        //
        // A field-named name with inner hops is still that one field child:
        // a pair's `key: (string (string_fragment) @n)` *is* the key string.
        // Not lifting there made the path ask for two string children, and
        // `@target` slid onto the value.
        && info.field.is_some()
        && let Some(name_node) = locate_name_node(parent, &info, probe)
        && name_node.id() == target.id()
    {
        return parent;
    }
    target
}

/// Does `node`'s name node come after the child the path descends into?
///
/// Sibling patterns in a tree-sitter query are an **ordered sequence**: they
/// have to appear in the order the grammar emits the children. The generator
/// writes the name pattern and then nests the next path entry, which is only
/// valid when the name actually precedes that child.
///
/// Two grammars where it does not:
///
/// ```text
/// struct_item        [ -=visibility_modifier  -=struct  name=type_identifier  body=... ]
/// function_signature [ return_type=type_identifier  name=identifier  parameters=... ]
/// ```
///
/// Bookmarking the `pub` or the return type puts the path child first, so
/// `(struct_item name: ... (visibility_modifier) @target)` cannot match and
/// tree-sitter rejects the whole query.
///
/// Compares by child index rather than byte offset: both are ordered the same
/// way, but an index is exactly the sequence tree-sitter matches against.
fn name_follows_child(
    node: Node,
    name_info: Option<&NameInfo>,
    child: Option<Node>,
    probe: Option<&FieldProbe<'_>>,
) -> bool {
    let (Some(info), Some(child)) = (name_info, child) else {
        return false;
    };
    // A name rendered as the node's own capture is not a sibling pattern at
    // all, so ordering cannot apply to it.
    if info.field.is_none() && node.kind() == info.direct_type {
        return false;
    }
    let Some(name_node) = locate_name_node(node, info, probe) else {
        return false;
    };

    let mut cursor = node.walk();
    let mut name_idx = None;
    let mut child_idx = None;
    for (i, c) in node.children(&mut cursor).enumerate() {
        if c.id() == name_node.id() {
            name_idx = Some(i);
        }
        if c.id() == child.id() {
            child_idx = Some(i);
        }
    }
    match (name_idx, child_idx) {
        (Some(n), Some(c)) => n > c,
        _ => false,
    }
}

/// The direct child of `node` that [`NameInfo`] was derived from.
///
/// Mirrors how `extract_name_info_direct` found it, so the index comparison in
/// [`name_follows_child`] is made against the node the query will actually
/// name.
fn locate_name_node<'t>(
    node: Node<'t>,
    info: &NameInfo,
    probe: Option<&FieldProbe<'_>>,
) -> Option<Node<'t>> {
    if let Some(ref field) = info.field {
        return name_child_by_own_field(node, field, probe);
    }
    // Fieldless: either a recovered intermediate (`direct_type` is the
    // intermediate kind) or a positional descendant match.
    let mut cursor = node.walk();
    node.named_children(&mut cursor).find(|c| c.kind() == info.direct_type)
}

/// Extract the "name" identifier from a node if it has one.
///
/// For callers not building a structural path, where there is no descendant to
/// exclude from [`recover_nested_name`].
fn extract_name_info(node: Node, source: &[u8]) -> Option<NameInfo> {
    extract_name_info_toward(node, source, None, None)
}

/// [`extract_name_info`], told which descendant the query is being built toward.
///
/// Only [`recover_nested_name`] uses `descendant_on_path`, to avoid naming an
/// intermediate that the structural path will already emit as its own pattern.
/// Passing `None` is safe — it just forgoes that de-duplication, which only
/// matters while walking a path.
fn extract_name_info_toward<'t>(
    node: Node<'t>,
    source: &[u8],
    descendant_on_path: Option<Node<'t>>,
    probe: Option<&FieldProbe<'_>>,
) -> Option<NameInfo> {
    if node.kind() == "class_member" || node.kind() == "declaration" {
        return extract_nested_name(node, source);
    }
    extract_name_info_direct_toward(node, source, descendant_on_path, probe)
}

/// Helper to recursively search for a "name" field in a node's children.
fn extract_nested_name(node: Node, source: &[u8]) -> Option<NameInfo> {
    if let Some(mut info) = extract_name_info_direct(node, source) {
        info.field = None; // Field name is relative to child, not node
        return Some(info);
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some(info) = extract_nested_name(child, source) {
            return Some(info);
        }
    }
    None
}

/// [`child_by_own_field`], restricted to a child that can be *named* in a query.
///
/// A field can hold an anonymous token, and an anonymous kind is not a node
/// type: it has to be written as a quoted literal, so `(init)` is rejected
/// where `"init"` compiles. Swift's initializer is the case in the tree:
///
/// ```text
/// init_declaration [ name=init  -=(  -=parameter  -=)  body=function_body ]
/// ```
///
/// `name` really is declared here, and the child really is the `init` keyword —
/// `is_named() == false`. Emitting `name: (init)` made *every* node inside a
/// Swift initializer unbookmarkable, 27 targets in the committed fixture alone.
///
/// Quoting it instead would compile but assert nothing: a keyword is the same
/// in every initializer, so it cannot tell two of them apart. Treating the
/// kind as nameless is both correct and more useful — `init_declaration` then
/// anchors on its position and parameters, exactly as it did before anyone
/// looked for a name.
///
/// Navigation keeps using [`child_by_own_field`]: descending into an anonymous
/// child to read its text is fine, since no node type is written out.
///
/// `probe` is what makes the last check possible: being present on the
/// *parsed tree* does not mean a field is writable in a *query*. See
/// [`FieldProbe::field_is_queryable`].
fn name_child_by_own_field<'t>(
    node: Node<'t>,
    field: &str,
    probe: Option<&FieldProbe<'_>>,
) -> Option<Node<'t>> {
    let child = child_by_own_field(node, field).filter(Node::is_named)?;
    match probe {
        Some(probe) if !probe.field_is_queryable(node.kind(), field) => None,
        _ => Some(child),
    }
}

/// Asks a grammar whether `(kind field: (_))` compiles, and remembers the answer.
///
/// The authority on query syntax is the query compiler, and it disagrees with
/// the tree API. Swift reports a `name` field on a parsed `type_annotation`:
///
/// ```text
/// type_annotation [ -=:  name=dictionary_type ]
/// ```
///
/// yet `(type_annotation name: (_))` is an "Impossible pattern". The same holds
/// for `dictionary_type` and `array_type`. Nothing observable on the node
/// explains it — `grammar_name` equals `kind`, so these are not aliases or
/// supertypes — the field simply is not in the compiler's static table for that
/// kind. Compare `(array_type element: (_))`, which does compile.
///
/// So the question is asked the only way that is reliable: compile a minimal
/// probe. Walking children answers "does this *instance* have the field"
/// (#239); [`Self::field_is_queryable`] answers "may a query say so at all"
/// (#267). Both are needed, and neither implies the other.
///
/// The cache lives **with the borrowed grammar** rather than in a `static`. A
/// process-global cache has to name the grammar in its key, and nothing on
/// [`Language`] identifies one: ABI version and node-kind count are shared by
/// unrelated builds, and the pointer inside `Language` is refcounted, so a
/// reloaded WASM grammar can land on a freed address. Codemark loads grammars
/// dynamically and the TUI reloads them in place, so both failure modes are
/// reachable — and a stale `false` *silently drops a name* instead of failing
/// loudly. Borrowing sidesteps identity entirely: the cache cannot outlive the
/// grammar it describes, so there is nothing to go stale.
///
/// Scoping it per generation does mean re-probing each `generate_query` call.
/// That is the cost the measurements already cover — 20 CLI `add`s take 4.14s
/// with and without the probe — while within a call the repeated hits (one per
/// path entry, five extraction sites) still collapse to one compile each.
struct FieldProbe<'a> {
    language: &'a Language,
    /// `(kind, field)` → whether a query may name that field on that kind.
    cache: RefCell<HashMap<(String, String), bool>>,
}

impl<'a> FieldProbe<'a> {
    fn new(language: &'a Language) -> Self {
        Self { language, cache: RefCell::new(HashMap::new()) }
    }

    /// Whether `(kind field: (_))` compiles against this grammar.
    fn field_is_queryable(&self, kind: &str, field: &str) -> bool {
        let key = (kind.to_string(), field.to_string());
        if let Some(&known) = self.cache.borrow().get(&key) {
            return known;
        }

        let valid =
            tree_sitter::Query::new(self.language, &format!("({kind} {field}: (_))")).is_ok();
        if !valid {
            // Dropping the field is the intended fallback, but it leaves the
            // query less anchored than it reads — log it so a bookmark that
            // resolves to the wrong node can be traced back to here rather
            // than looking like a generator bug.
            tracing::debug!(
                target: "codemark::query",
                kind,
                field,
                "query compiler rejects field; omitting it from the generated query"
            );
        }
        self.cache.borrow_mut().insert(key, valid);
        valid
    }
}

/// The child under `field` **only if** `node` itself declares that field.
///
/// [`Node::child_by_field_name`] looks through hidden nodes, so it answers "is
/// there a `name` somewhere beneath this?" rather than "does this kind have a
/// `name` field?". Those differ, and the gap produces queries tree-sitter
/// refuses to compile. Lua is the clean example:
///
/// ```text
/// assignment_statement [ -=variable_list  operator="="  -=expression_list ]
///   variable_list      [ name=identifier ]
/// ```
///
/// `assignment_statement.child_by_field_name("name")` returns the identifier —
/// found through the fieldless `variable_list` — but the kind has no `name`
/// field of its own, so `(assignment_statement name: (identifier))` is an
/// "Impossible pattern" and tree-sitter rejects the *entire* query. The
/// bookmark is then never created.
///
/// Checking the grammar's global field table is not enough: Lua *does* define
/// `name` (field id 15), just not on this kind. The question is only ever
/// answerable per node kind, which is what walking the direct children does.
fn child_by_own_field<'t>(node: Node<'t>, field: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .enumerate()
        .find(|(i, _)| u32::try_from(*i).is_ok_and(|i| node.field_name_for_child(i) == Some(field)))
        .map(|(_, child)| child)
}

/// A name sitting under a fieldless direct child, expressed positionally.
///
/// The companion to [`child_by_own_field`]. When a kind carries no `name` field
/// itself, the name is often one level down behind an intermediate the grammar
/// leaves fieldless — Lua's `assignment_statement > variable_list > identifier`.
/// Dropping the name entirely would still compile, but the query would be
/// purely positional and break the moment a sibling statement is inserted.
///
/// Returns the intermediate as `direct_type` and the identifier as
/// `inner_types`, which [`build_tier1_query`] renders as
/// `(variable_list (identifier) @cap)` — no field, so it compiles.
///
/// `descendant_on_path` is the node the query is being built *towards*, when
/// known. An intermediate that contains it is already its own entry in the
/// structural path, so naming it here would emit a second sibling pattern for a
/// child the node has only one of — impossible, for a different reason than the
/// missing field. Both grammars hit this:
///
/// ```text
/// method_signature [ -=function_signature ]       (Dart)
///   function_signature [ name=identifier ]        <-- already a path entry
///
/// assignment_statement [ -=variable_list ... ]    (Lua, target = variable_list)
///   variable_list [ name=identifier ]             <-- already a path entry
/// ```
fn recover_nested_name<'t>(
    node: Node<'t>,
    source: &[u8],
    descendant_on_path: Option<Node<'t>>,
    probe: Option<&FieldProbe<'_>>,
) -> Option<NameInfo> {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        // A bare identifier child is the caller's business, not an
        // intermediate: `extract_name_info_direct` handles that shape.
        if child.kind().contains("identifier") {
            continue;
        }
        // Would this intermediate also be emitted as its own pattern?
        if descendant_on_path.is_some_and(|d| {
            let mut up = Some(d);
            while let Some(n) = up {
                if n.id() == child.id() {
                    return true;
                }
                up = n.parent();
            }
            false
        }) {
            continue;
        }
        let Some(named) = name_child_by_own_field(child, "name", probe) else { continue };
        if !named.kind().contains("identifier") {
            continue;
        }
        return Some(NameInfo {
            field: None,
            direct_type: child.kind().to_string(),
            // `named` was found *through* the `name` field, so the hop can
            // assert it. A bare positional `(identifier)` would also match the
            // intermediate's other identifier children — a TS
            // `variable_declarator`'s `value`, letting a query for
            // `export const Foo = 1` match `export const Bar = Foo`.
            inner_types: vec![NameHop {
                field: Some("name".to_string()),
                kind: named.kind().into(),
                sole: false,
            }],
            text: node_text(named, source),
        });
    }
    None
}

/// Direct name extraction without recursion, to avoid infinite loops.
fn extract_name_info_direct(node: Node, source: &[u8]) -> Option<NameInfo> {
    extract_name_info_direct_toward(node, source, None, None)
}

/// [`extract_name_info_direct`], carrying the descendant to exclude from
/// [`recover_nested_name`].
fn extract_name_info_direct_toward<'t>(
    node: Node<'t>,
    source: &[u8],
    descendant_on_path: Option<Node<'t>>,
    probe: Option<&FieldProbe<'_>>,
) -> Option<NameInfo> {
    if std::env::var("CODEMARK_DEBUG_QUERY").is_ok() {
        eprintln!(
            "DEBUG: extract_name_info_direct: node={} at {:?}",
            node.kind(),
            node.byte_range()
        );
    }
    // If the node itself is an identifier, it is its own name.
    // Literals (boolean_literal, etc.) should not be treated as names because they
    // are often not searchable as node types in the same way.
    if node.kind().contains("identifier") {
        return Some(NameInfo {
            field: None,
            direct_type: node.kind().to_string(),
            inner_types: Vec::new(),
            text: node_text(node, source),
        });
    }

    // Try the "name" field first. `child_by_own_field` rather than
    // `child_by_field_name`: a name reachable only through a hidden node cannot
    // be written as `name:` against *this* kind.
    if let Some(name_node) = name_child_by_own_field(node, "name", probe) {
        if std::env::var("CODEMARK_DEBUG_QUERY").is_ok() {
            eprintln!("DEBUG:   found name field node={}", name_node.kind());
        }
        // For Swift user_type nodes (extensions), we need nested matching
        if name_node.kind() == "user_type" {
            let mut cursor = name_node.walk();
            for child in name_node.named_children(&mut cursor) {
                if child.kind() == "type_identifier" {
                    return Some(NameInfo {
                        field: Some("name".to_string()),
                        direct_type: "user_type".to_string(),
                        inner_types: vec![NameHop::positional("type_identifier")],
                        text: node_text(child, source),
                    });
                }
            }
        }
        return Some(NameInfo {
            field: Some("name".to_string()),
            direct_type: name_node.kind().to_string(),
            inner_types: Vec::new(),
            text: node_text(name_node, source),
        });
    }

    // For Rust impl_item: use "type" field as the name
    if node.kind() == "impl_item"
        && let Some(type_node) = name_child_by_own_field(node, "type", probe)
    {
        return Some(NameInfo {
            field: Some("type".to_string()),
            direct_type: type_node.kind().to_string(),
            inner_types: Vec::new(),
            text: node_text(type_node, source),
        });
    }

    // For TS export_statement / Python decorated_definition: the name lives on
    // the inner declaration.
    //
    // The inner `NameInfo`'s `field` is relative to *that* node, so it cannot
    // be reused verbatim — `(decorated_definition name: (identifier))` names a
    // field `decorated_definition` does not declare, which is an "Impossible
    // pattern". Re-express it as a nested positional match instead:
    // `(decorated_definition (function_definition (identifier) @n))`.
    //
    // These kinds are normally skipped by `is_wrapper_node`, so this path is
    // reached only when the wrapper is itself the bookmark target.
    //
    // The nesting must reach the *identifier*, not just the inner declaration's
    // name node. `export const Foo = 1` names itself through
    // `lexical_declaration > variable_declarator > identifier`, so capturing the
    // declarator would compare its whole text (`Foo = 1`) against `Foo` and
    // match nothing. Such a query still compiles, which is why the
    // impossible-pattern sweep cannot catch it.
    for field in ["declaration", "definition"] {
        if matches!(node.kind(), "export_statement" | "decorated_definition")
            && let Some(inner) = child_by_own_field(node, field)
            && let Some(info) = extract_name_info_direct(inner, source)
        {
            // The hop keeps `info.field`: that field belongs to the *inner*
            // declaration, which is emitted as its own pattern here, so it stays
            // valid — only the wrapper may not claim it. Dropping it would leave
            // a positional `(identifier)` free to bind the declarator's `value`
            // instead of its name.
            let mut inner_types = match locate_name_node(inner, &info, probe) {
                Some(n) => vec![NameHop {
                    field: info.field.clone(),
                    kind: n.kind().to_string(),
                    sole: false,
                }],
                None => {
                    vec![NameHop {
                        field: info.field.clone(),
                        kind: info.direct_type.clone(),
                        sole: false,
                    }]
                }
            };
            // The inner name was itself nested; carry those levels through.
            inner_types.extend(info.inner_types.iter().cloned());
            return Some(NameInfo {
                field: None,
                direct_type: inner.kind().to_string(),
                inner_types,
                text: info.text,
            });
        }
    }

    // For Rust match_arm: use pattern text
    if node.kind() == "match_arm"
        && let Some(pattern) = name_child_by_own_field(node, "pattern", probe)
    {
        return Some(NameInfo {
            field: Some("pattern".to_string()),
            direct_type: pattern.kind().to_string(),
            inner_types: Vec::new(),
            text: node_text(pattern, source),
        });
    }

    // For an object-literal `pair` (JSON, JavaScript, TypeScript): the key.
    //
    // A pair names itself through `key`, not `name`, so without this branch it
    // is nameless and every query through it is purely positional. That is
    // tolerable in code, where an object literal is a leaf, but in JSON the
    // pairs *are* the structure: `customer.address.city` and
    // `supplier.address.city` produced the same query and every nested line in
    // a JSON document was refused as ambiguous.
    //
    // A string key is matched on its content, so the predicate compares `city`
    // rather than `"city"` with its quotes. That needs exactly one named child:
    // an escape sequence splits the content into several, and the empty string
    // has none, so those compare the whole quoted key instead. The content hop
    // is anchored as the *only* child, or `"city"`'s pattern would also match
    // the leading `city` fragment of `"city\n"`.
    if node.kind() == "pair"
        && let Some(key) = name_child_by_own_field(node, "key", probe)
    {
        let content = (key.kind() == "string" && key.named_child_count() == 1)
            .then(|| key.named_child(0))
            .flatten();
        let (inner_types, text) = match content {
            Some(c) => (vec![NameHop::sole(c.kind())], node_text(c, source)),
            None => (Vec::new(), node_text(key, source)),
        };
        return Some(NameInfo {
            field: Some("key".to_string()),
            direct_type: key.kind().to_string(),
            inner_types,
            text,
        });
    }

    // For Swift switch_entry: use pattern or "default"
    if node.kind() == "switch_entry" {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() == "switch_pattern" {
                return Some(NameInfo {
                    field: None,
                    direct_type: "switch_pattern".to_string(),
                    inner_types: Vec::new(),
                    text: node_text(child, source),
                });
            }
            if child.kind() == "default_keyword" {
                return Some(NameInfo {
                    field: None,
                    direct_type: "default_keyword".to_string(),
                    inner_types: Vec::new(),
                    text: "default".to_string(),
                });
            }
        }
    }

    // Last resort. The kind has no `name` field of its own, but a name may
    // still be reachable through a fieldless intermediate child. Recover it
    // positionally — `(variable_list (identifier) @cap)` compiles where
    // `name: (identifier) @cap` does not — so the query keeps the name
    // predicate that makes a bookmark survive edits elsewhere in the file.
    //
    // Deliberately after the kind-specific branches above. Those encode a
    // chosen name for a kind (a `match_arm`'s pattern, not its value), and a
    // generic structural guess must not pre-empt a deliberate one.
    let recovered = recover_nested_name(node, source, descendant_on_path, probe);
    if let Some(ref info) = recovered
        && std::env::var("CODEMARK_DEBUG_QUERY").is_ok()
    {
        eprintln!(
            "DEBUG:   recovered nested name via {} > {:?}",
            info.direct_type, info.inner_types
        );
    }
    recovered
}

fn node_text(node: Node, source: &[u8]) -> String {
    std::str::from_utf8(&source[node.byte_range()]).unwrap_or("").to_string()
}

fn is_body_node(kind: &str) -> bool {
    matches!(
        kind,
        // Swift
        "class_body"
            | "enum_class_body"
            | "protocol_body"
            | "function_body"
            | "statements"
            | "computed_getter"
            // Rust
            | "declaration_list"
            | "field_declaration_list"
            | "enum_variant_list"
            | "block"
            // TypeScript
            | "interface_body"
            | "enum_body"
            | "statement_block"
            | "object_type"
            // Python (block already listed)
            // Go
            | "interface_type"
            | "struct_type"
            // Java / C#
            | "constructor_body"
            | "enum_body_declarations"
            // Dart
            | "class_member"
            | "declaration"
    )
}

/// Wrapper nodes that should be skipped in the structural path.
fn is_wrapper_node(kind: &str) -> bool {
    matches!(kind, "export_statement" | "decorated_definition")
}

/// Root node types across languages.
fn is_root_node(kind: &str) -> bool {
    matches!(kind, "source_file" | "program" | "module" | "compilation_unit")
}

/// Build a Tier 1 (exact) S-expression query from the structural path.
fn build_tier1_query(path: &[PathEntry]) -> String {
    if path.is_empty() {
        return String::new();
    }

    let depth = path.len();
    let mut capture_counter = 0;

    // Build the query recursively: outermost node first, target node last.
    // Predicates go inside each node's pattern, before the closing paren.
    fn build_node(
        path: &[PathEntry],
        idx: usize,
        depth: usize,
        indent: usize,
        counter: &mut usize,
    ) -> String {
        let entry = &path[idx];
        let is_target = idx == depth - 1;
        let pad = "  ".repeat(indent);
        let mut s = format!("{pad}({}", entry.node_type);

        // Name field with text predicate
        let mut inner_predicate = String::new();
        let mut outer_predicate = String::new();

        // Semantic info (if present)
        if let Some(ref semantic) = entry.semantic_info {
            match semantic {
                SemanticInfo::IfCondition(cond) => {
                    s.push_str(&format!("\n{pad}  condition: (_) @cond"));
                    inner_predicate.push_str(&format!(
                        "\n{pad}  (#eq? @cond \"{}\")",
                        escape_query_text(cond)
                    ));
                }
                SemanticInfo::CallTarget(func) => {
                    s.push_str(&format!("\n{pad}  (_) @func"));
                    inner_predicate.push_str(&format!(
                        "\n{pad}  (#eq? @func \"{}\")",
                        escape_query_text(func)
                    ));
                }
                SemanticInfo::AssignmentTarget(target_name) => {
                    s.push_str(&format!("\n{pad}  left: (_) @left"));
                    inner_predicate.push_str(&format!(
                        "\n{pad}  (#eq? @left \"{}\")",
                        escape_query_text(target_name)
                    ));
                }
                SemanticInfo::ReturnValue(val) => {
                    s.push_str(&format!("\n{pad}  value: (_) @val"));
                    inner_predicate
                        .push_str(&format!("\n{pad}  (#eq? @val \"{}\")", escape_query_text(val)));
                }
                SemanticInfo::BinaryOperator(op) => {
                    s.push_str(&format!("\n{pad}  operator: \"{}\"", escape_query_text(op)));
                }
            }
        }

        // Held separately so it can be placed after the nested child when the
        // grammar orders the name later; see `PathEntry::name_after_child`.
        let mut name_pattern = String::new();
        // The name this entry's capture was allocated, kept so the self-capture
        // branches below can reuse it verbatim.
        //
        // They append the capture *after* recursing, and used to reconstruct the
        // number as `*counter - 1`. That only holds when nothing consumed a
        // number in between — false as soon as a nested entry also takes one
        // (Rust's `scoped_identifier` inside `scoped_identifier`), which both
        // emitted a duplicate and left the predicate's capture unbound. See #270.
        let mut self_capture_name = None;
        if let Some(ref info) = entry.name_info {
            let capture_name = if is_target {
                "fn_name".to_string()
            } else {
                let name = format!("name{}", *counter);
                *counter += 1;
                name
            };
            self_capture_name = Some(capture_name.clone());

            // Determine if this landmark node gets a sticky capture
            let sticky_suffix = if let Some(ref tag) = entry.sticky_tag {
                format!(" @sticky.{}", tag)
            } else {
                String::new()
            };

            if !info.inner_types.is_empty() {
                // Nested name: e.g., name: (user_type (type_identifier) @capture).
                // The capture goes on the innermost kind so the predicate
                // compares the identifier's text, not an enclosing node's.
                // Each hop re-states the field it fills in its own parent, so a
                // name cannot be satisfied by a sibling under another field.
                let (last, outer) =
                    info.inner_types.split_last().expect("inner_types is non-empty in this branch");
                let mut nested = last.anchored(match last.field {
                    Some(ref f) => format!("{f}: ({}) @{capture_name}{sticky_suffix}", last.kind),
                    None => format!("({}) @{capture_name}{sticky_suffix}", last.kind),
                });
                for hop in outer.iter().rev() {
                    nested = hop.anchored(match hop.field {
                        Some(ref f) => format!("{f}: ({} {nested})", hop.kind),
                        None => format!("({} {nested})", hop.kind),
                    });
                }
                if let Some(ref field_name) = info.field {
                    name_pattern.push_str(&format!(
                        "\n{pad}  {}: ({} {nested})",
                        field_name, info.direct_type
                    ));
                } else {
                    name_pattern.push_str(&format!("\n{pad}  ({} {nested})", info.direct_type));
                }
                inner_predicate.push_str(&format!(
                    "\n{pad}  (#eq? @{} \"{}\")",
                    capture_name,
                    escape_query_text(&info.text)
                ));
            } else if let Some(ref field_name) = info.field {
                name_pattern.push_str(&format!(
                    "\n{pad}  {}: ({}) @{capture_name}{}",
                    field_name, info.direct_type, sticky_suffix
                ));
                inner_predicate.push_str(&format!(
                    "\n{pad}  (#eq? @{} \"{}\")",
                    capture_name,
                    escape_query_text(&info.text)
                ));
            } else {
                // Leaf node or descendant match without a field
                // Use the node itself as the capture if it matches the type
                if entry.node_type == info.direct_type {
                    // Handled at the end with s.push_str(" @capture_name")
                    outer_predicate.push_str(&format!(
                        "\n{pad}  (#eq? @{} \"{}\")",
                        capture_name,
                        escape_query_text(&info.text)
                    ));
                } else {
                    name_pattern.push_str(&format!(
                        "\n{pad}  ({}) @{}{}",
                        info.direct_type, capture_name, sticky_suffix
                    ));
                    inner_predicate.push_str(&format!(
                        "\n{pad}  (#eq? @{} \"{}\")",
                        capture_name,
                        escape_query_text(&info.text)
                    ));
                }
            }
        }

        let has_extras = !entry.extras.is_empty() || !entry.negated.is_empty();
        if is_target {
            if has_extras {
                s.push_str(&ordered_children(entry, &pad, &name_pattern, None));
                s.push_str(&inner_predicate);
                s.push_str(&extra_predicates(entry, &pad));
            } else {
                // No nested child, so there is nothing for the name to be
                // ordered against.
                s.push_str(&name_pattern);
                s.push_str(&inner_predicate);
            }
            s.push(')');

            // Add name capture if it was on the node itself. Reuses the
            // allocated name rather than restating `fn_name`, so this and the
            // predicate above cannot disagree about what the capture is called.
            if let Some(ref info) = entry.name_info
                && info.field.is_none()
                && entry.node_type == info.direct_type
                && let Some(ref capture_name) = self_capture_name
            {
                let sticky_suffix = if let Some(ref tag) = entry.sticky_tag {
                    format!(" @sticky.{}", tag)
                } else {
                    String::new()
                };
                s.push_str(&format!(" @{}{}", capture_name, sticky_suffix));
            }

            s.push_str(" @target");

            // Wrap in extra parens if we have an outer predicate
            if !outer_predicate.is_empty() {
                s = format!("{pad}({}{}", &s[pad.len()..], outer_predicate);
                s.push(')');
            }
        } else {
            // Sibling *node* patterns are an ordered sequence, so the name and
            // the nested child must appear in the order the grammar emits them.
            // Predicates are position-independent, so they stay where they were
            // to avoid churning the text of every already-stored query.
            let child_str = build_node(path, idx + 1, depth, indent + 1, counter);
            if has_extras {
                s.push_str(&ordered_children(entry, &pad, &name_pattern, Some(&child_str)));
                s.push_str(&inner_predicate);
                s.push_str(&extra_predicates(entry, &pad));
            } else if entry.name_after_child {
                s.push('\n');
                s.push_str(&child_str);
                s.push_str(&name_pattern);
                s.push_str(&inner_predicate);
            } else {
                s.push_str(&name_pattern);
                s.push_str(&inner_predicate);
                s.push('\n');
                s.push_str(&child_str);
            }
            s.push(')');

            // Add name capture if it was on the node itself. Reuses the name
            // allocated before recursing — the recursive call above has advanced
            // the shared counter, so it can no longer be derived from it (#270).
            if let Some(ref info) = entry.name_info
                && info.field.is_none()
                && entry.node_type == info.direct_type
                && let Some(ref capture_name) = self_capture_name
            {
                let sticky_suffix = if let Some(ref tag) = entry.sticky_tag {
                    format!(" @sticky.{}", tag)
                } else {
                    String::new()
                };
                s.push_str(&format!(" @{}{}", capture_name, sticky_suffix));
            }

            // Wrap in extra parens if we have an outer predicate
            if !outer_predicate.is_empty() {
                s = format!("{pad}({}{}", &s[pad.len()..], outer_predicate);
                s.push(')');
            }
        }

        s
    }

    build_node(path, 0, depth, 0, &mut capture_counter)
}

/// The child patterns of an entry with [`Extra`]s, in the order the grammar
/// emits the children: sibling patterns are an ordered sequence, so the name,
/// the extras and the nested path child must follow child order. Negated
/// fields are not children and go first.
fn ordered_children(
    entry: &PathEntry,
    pad: &str,
    name_pattern: &str,
    child: Option<&str>,
) -> String {
    let (name_index, child_index) = entry.layout.unwrap_or((None, None));
    let mut parts: Vec<(usize, String)> = Vec::new();
    if !name_pattern.is_empty() {
        let fallback = if entry.name_after_child { usize::MAX } else { 0 };
        parts.push((name_index.unwrap_or(fallback), name_pattern.to_string()));
    }
    if let Some(child) = child {
        parts.push((child_index.unwrap_or(usize::MAX), format!("\n{child}")));
    }
    for extra in &entry.extras {
        parts.push((extra.index, format!("\n{pad}  {}", extra.pattern)));
    }
    parts.sort_by_key(|(index, _)| *index);
    let mut s: String = entry.negated.iter().map(|f| format!("\n{pad}  !{f}")).collect();
    s.extend(parts.into_iter().map(|(_, part)| part));
    s
}

fn extra_predicates(entry: &PathEntry, pad: &str) -> String {
    entry
        .extras
        .iter()
        .flat_map(|e| e.captures.iter().zip(&e.texts))
        .map(|(capture, text)| {
            format!("\n{pad}  (#eq? @{capture} \"{}\")", escape_query_text(text))
        })
        .collect()
}

fn escape_query_text(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r")
}

/// Extract semantic information from a node for fine-grained targeting.
///
/// Each variant here is emitted as a *field constraint* (`condition:`, `left:`,
/// `value:`), so these lookups use [`child_by_own_field`] for the same reason
/// the name extraction does: a field reachable only through a hidden node
/// cannot be written against this kind. Lua's `assignment_statement` has no
/// `left` field — its operands sit under fieldless `variable_list` /
/// `expression_list` children.
fn extract_semantic_info(node: Node, source: &[u8]) -> Option<SemanticInfo> {
    match node.kind() {
        "if_statement" | "if_expression" => {
            // Extract the condition
            if let Some(cond) = child_by_own_field(node, "condition") {
                let text = node_text(cond, source);
                return Some(SemanticInfo::IfCondition(text));
            }
        }
        "call_expression" | "macro_invocation" => {
            // Extract the function being called
            if let Some(func) = node.child_by_field_name("function").or_else(|| node.named_child(0))
            {
                let text = node_text(func, source);
                return Some(SemanticInfo::CallTarget(text));
            }
        }
        "assignment_expression" | "assignment_statement" | "short_var_declaration" => {
            // Extract the variable being assigned
            if let Some(left) = child_by_own_field(node, "left") {
                let text = node_text(left, source);
                return Some(SemanticInfo::AssignmentTarget(text));
            } else if node.kind() == "short_var_declaration"
                && let Some(left) = node.named_child(0)
            {
                let text = node_text(left, source);
                return Some(SemanticInfo::AssignmentTarget(text));
            }
        }
        "return_statement" => {
            // Extract the return value
            if let Some(value) = child_by_own_field(node, "value") {
                let text = node_text(value, source);
                if !text.trim().is_empty() {
                    return Some(SemanticInfo::ReturnValue(text));
                }
            }
        }
        _ => {}
    }
    None
}

/// Extract an identifier from a node for fallback naming.
fn extract_identifier_from_node(node: Node, source: &[u8]) -> Option<String> {
    // Try to find any identifier child
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind().contains("identifier") {
            return Some(node_text(child, source));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::languages::{Language as CodemarkLang, Parser};

    // A profile-declared landmark kind that is *not* in the built-in
    // `DECLARATION_TYPES` union — models a dynamic (WASM) grammar's manifest.
    #[test]
    fn is_landmark_kind_honors_profile_only_kinds() {
        let profile = Profile {
            landmark_kinds: vec!["local_function_declaration".into()],
            ..Profile::default()
        };
        // Not in the static union, but present in the profile → landmark.
        assert!(!DECLARATION_TYPES.contains(&"local_function_declaration"));
        assert!(is_landmark_kind("local_function_declaration", &profile));
    }

    // Static languages carry a profile whose `landmark_kinds` may omit kinds
    // that the built-in union still covers — the fallback must preserve them.
    #[test]
    fn is_landmark_kind_falls_back_to_static_union() {
        let empty = Profile::default();
        // `function_item` is in DECLARATION_TYPES but not in an empty profile.
        assert!(DECLARATION_TYPES.contains(&"function_item"));
        assert!(is_landmark_kind("function_item", &empty));
    }

    #[test]
    fn is_landmark_kind_rejects_unknown_kinds() {
        let empty = Profile::default();
        assert!(!is_landmark_kind("identifier", &empty));
        assert!(!is_landmark_kind("comment", &empty));
    }

    // End-to-end guard that the profile is actually threaded through path
    // building: a profile that promotes `block` (never in DECLARATION_TYPES)
    // to a landmark must flip `is_landmark` on the `block` path entry, while
    // the default (empty) profile leaves it non-landmark. This is the behavior
    // dynamic (WASM) grammars rely on for their manifest landmarks.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn build_structural_path_uses_profile_landmarks() {
        let source = b"fn outer() {\n    let x = 1;\n}\n";
        let mut parser = Parser::new(crate::testing::grammar("rust")).unwrap();
        let tree = parser.parse(source).unwrap();
        // Target the `let` statement so `block` is an ancestor in the path.
        let target = tree.root_node().descendant_for_byte_range(17, 27).unwrap();

        assert!(!DECLARATION_TYPES.contains(&"block"));

        let default_profile = Profile::default();
        let default_path = build_structural_path(target, source, &default_profile, None, None);
        let default_block = default_path.iter().find(|e| e.node_type == "block");
        assert!(default_block.is_some(), "expected a `block` entry in the path");
        assert!(
            !default_block.unwrap().is_landmark,
            "`block` must not be a landmark under the default profile"
        );

        let custom_profile = Profile { landmark_kinds: vec!["block".into()], ..Profile::default() };
        let custom_path = build_structural_path(target, source, &custom_profile, None, None);
        let custom_block = custom_path.iter().find(|e| e.node_type == "block").unwrap();
        assert!(
            custom_block.is_landmark,
            "`block` must become a landmark when the profile lists it"
        );
    }

    async fn parse_fixture(name: &str) -> (Tree, String) {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../tests/fixtures/swift/{name}"));
        let mut parser = Parser::new(crate::testing::grammar("swift")).unwrap();
        let provider = crate::vfs::LocalFileProvider;
        parser.parse_file(&fixture, &provider).await.unwrap()
    }

    fn find_function_byte_range(tree: &Tree, source: &str, func_name: &str) -> (usize, usize) {
        fn search(node: Node, source: &str, name: &str) -> Option<(usize, usize)> {
            if node.kind() == "function_declaration"
                && let Some(name_node) = node.child_by_field_name("name")
            {
                let text = &source[name_node.byte_range()];
                if text == name {
                    return Some((node.start_byte(), node.end_byte()));
                }
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if let Some(range) = search(child, source, name) {
                    return Some(range);
                }
            }
            None
        }
        search(tree.root_node(), source, func_name)
            .unwrap_or_else(|| panic!("function '{func_name}' not found in fixture"))
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn generate_query_for_top_level_function() {
        let (tree, source) = parse_fixture("auth_service.swift").await;
        let range = find_function_byte_range(&tree, &source, "createDefaultAuthService");
        let cm_lang = crate::testing::grammar("swift");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_node_type, "function_declaration");
        assert_eq!(result.target_name.as_deref(), Some("createDefaultAuthService"));

        // Verify the generated query finds exactly the right node
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1);
        assert!(matches[0].node_text.contains("createDefaultAuthService"));
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn generate_query_for_class_method() {
        let (tree, source) = parse_fixture("auth_service.swift").await;
        let range = find_function_byte_range(&tree, &source, "validateToken");
        let cm_lang = crate::testing::grammar("swift");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_node_type, "function_declaration");
        assert_eq!(result.target_name.as_deref(), Some("validateToken"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1);
        assert!(matches[0].node_text.contains("validateToken"));
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn generate_query_for_private_method() {
        let (tree, source) = parse_fixture("auth_service.swift").await;
        let range = find_function_byte_range(&tree, &source, "decode");
        let cm_lang = crate::testing::grammar("swift");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("decode"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn generate_query_for_extension_method() {
        let (tree, source) = parse_fixture("auth_service.swift").await;
        let range = find_function_byte_range(&tree, &source, "invalidateCache");
        let cm_lang = crate::testing::grammar("swift");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("invalidateCache"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn generated_query_round_trips() {
        let (tree, source) = parse_fixture("auth_service.swift").await;
        let cm_lang = crate::testing::grammar("swift");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        // For each function in the fixture, generate a query and verify it matches
        let functions = [
            "validateToken",
            "refreshToken",
            "decode",
            "encode",
            "checkPermission",
            "invalidateCache",
            "cacheSize",
            "createDefaultAuthService",
        ];

        for func_name in functions {
            let range = find_function_byte_range(&tree, &source, func_name);
            let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
            let matches =
                matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();

            assert!(
                !matches.is_empty(),
                "query for '{func_name}' returned no matches: {}",
                result.query
            );
            // Verify the match covers the original byte range
            let m = &matches[0];
            assert!(
                m.byte_range.0 <= range.0 && m.byte_range.1 >= range.1,
                "match for '{func_name}' doesn't cover original range"
            );
        }
    }

    // --- Rust tests ---

    async fn parse_rust_fixture(name: &str) -> (Tree, String) {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../tests/fixtures/rust/{name}"));
        let mut parser = Parser::new(crate::testing::grammar("rust")).unwrap();
        let provider = crate::vfs::LocalFileProvider;
        parser.parse_file(&fixture, &provider).await.unwrap()
    }

    fn find_rust_function_byte_range(tree: &Tree, source: &str, func_name: &str) -> (usize, usize) {
        fn search(node: Node, source: &str, name: &str) -> Option<(usize, usize)> {
            if node.kind() == "function_item"
                && let Some(name_node) = node.child_by_field_name("name")
                && &source[name_node.byte_range()] == name
            {
                return Some((node.start_byte(), node.end_byte()));
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if let Some(range) = search(child, source, name) {
                    return Some(range);
                }
            }
            None
        }
        search(tree.root_node(), source, func_name)
            .unwrap_or_else(|| panic!("function '{func_name}' not found in Rust fixture"))
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn rust_top_level_function() {
        let (tree, source) = parse_rust_fixture("auth_service.rs").await;
        let range = find_rust_function_byte_range(&tree, &source, "create_default_auth_service");
        let cm_lang = crate::testing::grammar("rust");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_node_type, "function_item");
        assert_eq!(result.target_name.as_deref(), Some("create_default_auth_service"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn rust_impl_method() {
        let (tree, source) = parse_rust_fixture("auth_service.rs").await;
        let range = find_rust_function_byte_range(&tree, &source, "decode");
        let cm_lang = crate::testing::grammar("rust");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("decode"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
        assert!(matches[0].node_text.contains("fn decode"));
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn rust_trait_impl_method() {
        let (tree, source) = parse_rust_fixture("auth_service.rs").await;
        // validate_token appears both in the trait and in the impl
        let range = find_rust_function_byte_range(&tree, &source, "validate_token");
        let cm_lang = crate::testing::grammar("rust");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        // Should match at least 1 (may match trait decl too if query isn't precise enough)
        assert!(!matches.is_empty(), "query:\n{}", result.query);
    }

    /// A selection spanning a statement and the function after it keeps
    /// both: only attached lines (attributes, comments) fold into the
    /// declaration they precede.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn statement_before_a_declaration_is_not_dropped() {
        let cm_lang = crate::testing::grammar("python");
        let mut parser = Parser::new(cm_lang.clone()).unwrap();
        let profile = cm_lang.profile();

        let source = "print(\"setup\")\ndef hello():\n    pass\n";
        let tree = parser.parse(source.as_bytes()).unwrap();
        let range = (0, source.trim_end().len());
        assert!(attached_landmark(tree.root_node(), source.as_bytes(), range, profile).is_none());

        let source = "# greets\ndef hello():\n    pass\n";
        let tree = parser.parse(source.as_bytes()).unwrap();
        let range = (0, source.trim_end().len());
        let landmark = attached_landmark(tree.root_node(), source.as_bytes(), range, profile)
            .expect("a comment is an attached line");
        assert_eq!(landmark.kind(), "function_definition");
    }

    /// Each occurrence of `needle` in `source` gets a Rust query
    /// that matches it and nothing else.
    fn assert_each_unique(source: &str, needle: &str) -> Vec<String> {
        let cm_lang = crate::testing::grammar("rust");
        let mut parser = Parser::new(cm_lang.clone()).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        let lang = cm_lang.tree_sitter_language();
        let mut queries = Vec::new();
        for (nth, (start, _)) in source.match_indices(needle).enumerate() {
            let range = (start, start + needle.len());
            let result = generate_query(&tree, source.as_bytes(), range, &lang, cm_lang.profile())
                .unwrap_or_else(|e| panic!("occurrence #{nth}: {e}"));
            let matches =
                matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
            assert_eq!(matches.len(), 1, "occurrence #{nth} is not unique:\n{}", result.query);
            assert_eq!(matches[0].byte_range, range, "occurrence #{nth} found elsewhere");
            queries.push(result.query);
        }
        queries
    }

    /// Naming a capture must not touch the source text it compares against,
    /// even when that text looks like the capture placeholder.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_discriminator_text_is_never_rewritten() {
        let source = "struct W;\n\
                      impl __discriminator__0_ for W {\n    fn render(&self) {}\n}\n\
                      impl Other for W {\n    fn render(&self) {}\n}\n";
        let queries = assert_each_unique(source, "fn render(&self) {}");
        assert!(queries[0].contains("\"__discriminator__0_\""), "{}", queries[0]);
    }

    /// Look-alikes that differ in two places of one child need both in one
    /// pattern: two patterns would ask for two `trait` children.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn two_differences_in_one_child_are_combined() {
        let source = "struct Foo;\n\
                      impl Trait<u8, u16> for Foo {\n    fn run(&self) {}\n}\n\
                      impl Trait<u8, u32> for Foo {\n    fn run(&self) {}\n}\n\
                      impl Trait<u64, u16> for Foo {\n    fn run(&self) {}\n}\n";
        assert_each_unique(source, "fn run(&self) {}");
    }

    /// The same texts in another order are still a difference: the combined
    /// pattern is ordered, even though look-alike filtering is not.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn reordered_differences_in_one_child_are_told_apart() {
        let source = "struct Foo;\n\
                      impl Trait<u8, u16> for Foo {\n    fn run(&self) {}\n}\n\
                      impl Trait<u16, u8> for Foo {\n    fn run(&self) {}\n}\n";
        assert_each_unique(source, "fn run(&self) {}");
    }

    /// #350: the same method in `impl T`, `impl A for T` and `impl B for T`
    /// differs only in the impl's `trait` field. Each gets a query unique to
    /// it: `!trait` for the inherent impl, `trait: ...` for the others.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn rust_same_method_in_inherent_and_trait_impls() {
        let source = "struct W;\n\
                      impl W {\n    fn render(&self) {}\n}\n\
                      impl A for W {\n    fn render(&self) {}\n}\n\
                      impl B for W {\n    fn render(&self) {}\n}\n";
        let cm_lang = crate::testing::grammar("rust");
        let mut parser = Parser::new(cm_lang.clone()).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        let lang = cm_lang.tree_sitter_language();

        for (nth, (start, _)) in source.match_indices("fn render(&self) {}").enumerate() {
            let range = (start, start + "fn render(&self) {}".len());
            let result =
                generate_query(&tree, source.as_bytes(), range, &lang, cm_lang.profile()).unwrap();
            let matches =
                matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
            assert_eq!(matches.len(), 1, "render #{nth} is not unique:\n{}", result.query);
            assert_eq!(matches[0].byte_range, range, "render #{nth} found elsewhere");
            let expected = ["!trait", "\"A\"", "\"B\""][nth];
            assert!(result.query.contains(expected), "render #{nth}:\n{}", result.query);
        }
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn rust_generic_function() {
        let (tree, source) = parse_rust_fixture("auth_service.rs").await;
        let range = find_rust_function_byte_range(&tree, &source, "validate_and_check");
        let cm_lang = crate::testing::grammar("rust");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("validate_and_check"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn rust_round_trips() {
        let (tree, source) = parse_rust_fixture("auth_service.rs").await;
        let cm_lang = crate::testing::grammar("rust");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let functions = [
            "new",
            "decode",
            "encode",
            "check_permission",
            "create_default_auth_service",
            "validate_and_check",
        ];

        for func_name in functions {
            let range = find_rust_function_byte_range(&tree, &source, func_name);
            let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
            let matches =
                matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();

            assert!(
                !matches.is_empty(),
                "query for '{func_name}' returned no matches: {}",
                result.query
            );
        }
    }

    // --- TypeScript tests ---

    async fn parse_ts_fixture(name: &str) -> (Tree, String) {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../tests/fixtures/typescript/{name}"));
        let mut parser = Parser::new(crate::testing::grammar("typescript")).unwrap();
        let provider = crate::vfs::LocalFileProvider;
        parser.parse_file(&fixture, &provider).await.unwrap()
    }

    fn find_ts_function_byte_range(tree: &Tree, source: &str, func_name: &str) -> (usize, usize) {
        fn search(node: Node, source: &str, name: &str) -> Option<(usize, usize)> {
            let kind = node.kind();
            if (kind == "function_declaration" || kind == "method_definition")
                && let Some(name_node) = node.child_by_field_name("name")
                && &source[name_node.byte_range()] == name
            {
                return Some((node.start_byte(), node.end_byte()));
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if let Some(range) = search(child, source, name) {
                    return Some(range);
                }
            }
            None
        }
        search(tree.root_node(), source, func_name)
            .unwrap_or_else(|| panic!("function '{func_name}' not found in TS fixture"))
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn ts_top_level_function() {
        let (tree, source) = parse_ts_fixture("auth_service.ts").await;
        let range = find_ts_function_byte_range(&tree, &source, "validateAndCheck");
        let cm_lang = crate::testing::grammar("typescript");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("validateAndCheck"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn ts_class_method() {
        let (tree, source) = parse_ts_fixture("auth_service.ts").await;
        let range = find_ts_function_byte_range(&tree, &source, "validateToken");
        let cm_lang = crate::testing::grammar("typescript");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("validateToken"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn ts_private_method() {
        let (tree, source) = parse_ts_fixture("auth_service.ts").await;
        let range = find_ts_function_byte_range(&tree, &source, "decode");
        let cm_lang = crate::testing::grammar("typescript");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("decode"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    // --- TSX tests ---

    /// The `tsx` grammar exists because `typescript` cannot parse JSX. Loading
    /// by name is not enough: the grammar has to parse a component cleanly,
    /// and a bookmark on it has to resolve — including after the file moves
    /// around it, which is what resolution is for.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn tsx_component_parses_and_its_bookmark_resolves() {
        let source = "\
import { useState } from 'react';

export function Counter({ start }: { start: number }) {
  const [count, setCount] = useState(start);
  return (
    <button className=\"counter\" onClick={() => setCount(count + 1)}>
      {count}
    </button>
  );
}

export function Label({ text }: { text: string }) {
  return <span>{text}</span>;
}
";
        // The reason for the split: TypeScript's grammar errors on this file.
        let mut ts = Parser::new(crate::testing::grammar("typescript")).unwrap();
        assert!(
            ts.parse(source.as_bytes()).unwrap().root_node().has_error(),
            "typescript should not parse JSX; if it now does, the tsx split needs revisiting"
        );

        let cm_lang = crate::testing::grammar("tsx");
        let mut parser = Parser::new(cm_lang.clone()).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        assert!(!tree.root_node().has_error(), "tsx failed to parse:\n{}", tree.root_node());

        let lang = cm_lang.tree_sitter_language();
        let range = find_ts_function_byte_range(&tree, source, "Counter");
        let result =
            generate_query(&tree, source.as_bytes(), range, &lang, cm_lang.profile()).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("Counter"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);

        // Code added above the component shifts every byte offset; the query
        // must still find it, and only it.
        let edited = format!("const VERSION = 2;\n\n{source}");
        let edited_tree = parser.parse(edited.as_bytes()).unwrap();
        assert!(!edited_tree.root_node().has_error());
        let matches =
            matcher::run_query(&result.query, &edited_tree, edited.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query after edit:\n{}", result.query);
    }

    /// Byte range of 1-based `line`, without its newline — what `--range N`
    /// hands the generator.
    fn line_byte_range(source: &str, line: usize) -> (usize, usize) {
        let start = source.lines().take(line - 1).map(|l| l.len() + 1).sum::<usize>();
        (start, start + source.lines().nth(line - 1).unwrap().len())
    }

    /// The `"city": ...,` line in two objects that differ only in their keys —
    /// the shape of every nested line in a JSON document, where `pair` is the
    /// only kind with a name.
    const PAIR_KEYS: &str = r#"const invoice = {
  "customer": {
    "address": {
      "city": "Springfield",
      "country": "US"
    }
  },
  "supplier": {
    "address": {
      "city": "Shelbyville",
      "country": "US"
    }
  }
};
"#;

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn a_key_does_not_match_a_longer_key_with_an_escape() {
        // `"city\n"` parses as fragment `city` + escape `\n`. Without anchors,
        // `"city"`'s pattern matched that leading fragment too, so the pair was
        // ambiguous and the selection widened to the whole object.
        let source = "const obj = {\n  \"city\": 1,\n  \"city\\n\": 2,\n};\n";
        let cm_lang = crate::testing::grammar("typescript");
        let tree = Parser::new(cm_lang.clone()).unwrap().parse(source.as_bytes()).unwrap();
        let lang = cm_lang.tree_sitter_language();

        let range = line_byte_range(source, 2);
        let result =
            generate_query(&tree, source.as_bytes(), range, &lang, cm_lang.profile()).unwrap();
        assert_eq!(result.target_node_type, "pair", "query:\n{}", result.query);
        assert_eq!(result.target_name.as_deref(), Some("city"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn selecting_a_quoted_key_captures_the_key_not_the_value() {
        // The pair names itself through this very key. Naming it *and*
        // descending into it asks for two string children, so `@target` slid
        // onto the value and the bookmark landed on "Springfield".
        let source = "const obj = { \"city\": \"Springfield\" };\n";
        let cm_lang = crate::testing::grammar("typescript");
        let tree = Parser::new(cm_lang.clone()).unwrap().parse(source.as_bytes()).unwrap();
        let lang = cm_lang.tree_sitter_language();

        let start = source.find("\"city\"").unwrap();
        let range = (start, start + "\"city\"".len());
        let result =
            generate_query(&tree, source.as_bytes(), range, &lang, cm_lang.profile()).unwrap();

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
        assert!(
            matches[0].byte_range.0 <= range.0 && matches[0].byte_range.1 >= range.1,
            "captured {:?} ({:?}), which does not contain the selected key:\n{}",
            matches[0].byte_range,
            matches[0].node_text,
            result.query
        );
        // The bookmark's content hash is taken over `byte_range` and compared
        // against what resolution captures. Reporting the key while the query
        // captures the pair made every such bookmark drift without an edit.
        assert_eq!(
            result.byte_range, matches[0].byte_range,
            "reported range differs from the captured node:\n{}",
            result.query
        );
        assert_eq!(result.target_node_type, "pair");
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn comma_trim_keeps_the_wider_target_when_members_look_alike() {
        // Each `x` has a name, but the same one: narrowing to the first turns
        // a bookmarkable line into an ambiguous query. The array is unique.
        let source = "const values = [\n  x,\n  x,\n];\n";
        let cm_lang = crate::testing::grammar("typescript");
        let tree = Parser::new(cm_lang.clone()).unwrap().parse(source.as_bytes()).unwrap();
        let lang = cm_lang.tree_sitter_language();

        let range = line_byte_range(source, 2);
        let result =
            generate_query(&tree, source.as_bytes(), range, &lang, cm_lang.profile()).unwrap();
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn pair_line_with_trailing_comma_targets_the_pair() {
        let cm_lang = crate::testing::grammar("typescript");
        let tree = Parser::new(cm_lang.clone()).unwrap().parse(PAIR_KEYS.as_bytes()).unwrap();
        let lang = cm_lang.tree_sitter_language();

        // The comma after the value is a sibling of the pair, not part of it.
        // Selecting the whole line used to resolve to the enclosing object.
        let range = line_byte_range(PAIR_KEYS, 4);
        let result =
            generate_query(&tree, PAIR_KEYS.as_bytes(), range, &lang, cm_lang.profile()).unwrap();
        assert_eq!(result.target_node_type, "pair", "query:\n{}", result.query);
        assert_eq!(result.target_name.as_deref(), Some("city"));
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn pair_keys_disambiguate_identically_shaped_objects() {
        let cm_lang = crate::testing::grammar("typescript");
        let tree = Parser::new(cm_lang.clone()).unwrap().parse(PAIR_KEYS.as_bytes()).unwrap();
        let lang = cm_lang.tree_sitter_language();

        // `supplier.address.city`. Without key names the path is just
        // pair > object > pair > object > pair, which `customer` matches too.
        let range = line_byte_range(PAIR_KEYS, 10);
        let result =
            generate_query(&tree, PAIR_KEYS.as_bytes(), range, &lang, cm_lang.profile()).unwrap();
        assert!(
            result.query.contains("key: (string . (string_fragment)"),
            "a string key should match on its content, without quotes:\n{}",
            result.query
        );

        let matches =
            matcher::run_query(&result.query, &tree, PAIR_KEYS.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
        assert_eq!(
            matches[0].start_point.0, 9,
            "matched the wrong `city` — the query lost a key on the way down:\n{}",
            result.query
        );
    }

    // --- Python tests ---

    async fn parse_py_fixture(name: &str) -> (Tree, String) {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../tests/fixtures/python/{name}"));
        let mut parser = Parser::new(crate::testing::grammar("python")).unwrap();
        let provider = crate::vfs::LocalFileProvider;
        parser.parse_file(&fixture, &provider).await.unwrap()
    }

    fn find_py_function_byte_range(tree: &Tree, source: &str, func_name: &str) -> (usize, usize) {
        fn search(node: Node, source: &str, name: &str) -> Option<(usize, usize)> {
            let kind = node.kind();
            if kind == "function_definition"
                && let Some(name_node) = node.child_by_field_name("name")
                && &source[name_node.byte_range()] == name
            {
                return Some((node.start_byte(), node.end_byte()));
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if let Some(range) = search(child, source, name) {
                    return Some(range);
                }
            }
            None
        }
        search(tree.root_node(), source, func_name)
            .unwrap_or_else(|| panic!("function '{func_name}' not found in Python fixture"))
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn py_top_level_function() {
        let (tree, source) = parse_py_fixture("auth_service.py").await;
        let range = find_py_function_byte_range(&tree, &source, "create_default_auth_service");
        let cm_lang = crate::testing::grammar("python");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("create_default_auth_service"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn py_class_method() {
        let (tree, source) = parse_py_fixture("auth_service.py").await;
        let range = find_py_function_byte_range(&tree, &source, "validate_token");
        let cm_lang = crate::testing::grammar("python");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("validate_token"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert!(!matches.is_empty(), "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn py_private_method() {
        let (tree, source) = parse_py_fixture("auth_service.py").await;
        let range = find_py_function_byte_range(&tree, &source, "_decode");
        let cm_lang = crate::testing::grammar("python");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("_decode"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert!(!matches.is_empty(), "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn py_decorated_function() {
        let (tree, source) = parse_py_fixture("auth_service.py").await;
        let range = find_py_function_byte_range(&tree, &source, "require_auth");
        let cm_lang = crate::testing::grammar("python");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("require_auth"));

        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    // --- Go tests ---

    async fn parse_go_fixture(name: &str) -> (Tree, String) {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../tests/fixtures/go/{name}"));
        let mut parser = Parser::new(crate::testing::grammar("go")).unwrap();
        let provider = crate::vfs::LocalFileProvider;
        parser.parse_file(&fixture, &provider).await.unwrap()
    }

    fn find_go_function_range(tree: &Tree, source: &str, func_name: &str) -> (usize, usize) {
        fn search(node: Node, source: &str, name: &str) -> Option<(usize, usize)> {
            let kind = node.kind();
            if (kind == "function_declaration" || kind == "method_declaration")
                && let Some(name_node) = node.child_by_field_name("name")
                && &source[name_node.byte_range()] == name
            {
                return Some((node.start_byte(), node.end_byte()));
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if let Some(r) = search(child, source, name) {
                    return Some(r);
                }
            }
            None
        }
        search(tree.root_node(), source, func_name)
            .unwrap_or_else(|| panic!("function '{func_name}' not found in Go fixture"))
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn go_free_function() {
        let (tree, source) = parse_go_fixture("auth_service.go").await;
        let range = find_go_function_range(&tree, &source, "CreateDefaultAuthService");
        let cm_lang = crate::testing::grammar("go");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("CreateDefaultAuthService"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn go_method() {
        let (tree, source) = parse_go_fixture("auth_service.go").await;
        let range = find_go_function_range(&tree, &source, "ValidateToken");
        let cm_lang = crate::testing::grammar("go");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert!(!matches.is_empty(), "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn go_private_method() {
        let (tree, source) = parse_go_fixture("auth_service.go").await;
        let range = find_go_function_range(&tree, &source, "decode");
        let cm_lang = crate::testing::grammar("go");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("decode"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    // --- Java tests ---

    async fn parse_java_fixture(name: &str) -> (Tree, String) {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../tests/fixtures/java/{name}"));
        let mut parser = Parser::new(crate::testing::grammar("java")).unwrap();
        let provider = crate::vfs::LocalFileProvider;
        parser.parse_file(&fixture, &provider).await.unwrap()
    }

    fn find_java_range(tree: &Tree, source: &str, method_name: &str) -> (usize, usize) {
        fn search(node: Node, source: &str, name: &str) -> Option<(usize, usize)> {
            if (node.kind() == "method_declaration" || node.kind() == "constructor_declaration")
                && let Some(name_node) = node.child_by_field_name("name")
                && &source[name_node.byte_range()] == name
            {
                return Some((node.start_byte(), node.end_byte()));
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if let Some(r) = search(child, source, name) {
                    return Some(r);
                }
            }
            None
        }
        search(tree.root_node(), source, method_name)
            .unwrap_or_else(|| panic!("method '{method_name}' not found in Java fixture"))
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn java_method() {
        let (tree, source) = parse_java_fixture("AuthService.java").await;
        let range = find_java_range(&tree, &source, "validateToken");
        let cm_lang = crate::testing::grammar("java");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("validateToken"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn java_private_method() {
        let (tree, source) = parse_java_fixture("AuthService.java").await;
        let range = find_java_range(&tree, &source, "decode");
        let cm_lang = crate::testing::grammar("java");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("decode"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn java_static_method() {
        let (tree, source) = parse_java_fixture("AuthService.java").await;
        let range = find_java_range(&tree, &source, "createDefault");
        let cm_lang = crate::testing::grammar("java");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("createDefault"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    // --- C# tests ---

    async fn parse_csharp_fixture(name: &str) -> (Tree, String) {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../tests/fixtures/csharp/{name}"));
        let mut parser = Parser::new(crate::testing::grammar("c_sharp")).unwrap();
        let provider = crate::vfs::LocalFileProvider;
        parser.parse_file(&fixture, &provider).await.unwrap()
    }

    fn find_csharp_range(tree: &Tree, source: &str, method_name: &str) -> (usize, usize) {
        fn search(node: Node, source: &str, name: &str) -> Option<(usize, usize)> {
            if node.kind() == "method_declaration"
                && let Some(name_node) = node.child_by_field_name("name")
                && &source[name_node.byte_range()] == name
            {
                return Some((node.start_byte(), node.end_byte()));
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if let Some(r) = search(child, source, name) {
                    return Some(r);
                }
            }
            None
        }
        search(tree.root_node(), source, method_name)
            .unwrap_or_else(|| panic!("method '{method_name}' not found in C# fixture"))
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn csharp_method() {
        let (tree, source) = parse_csharp_fixture("AuthService.cs").await;
        let range = find_csharp_range(&tree, &source, "ValidateToken");
        let cm_lang = crate::testing::grammar("c_sharp");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("ValidateToken"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn csharp_private_method() {
        let (tree, source) = parse_csharp_fixture("AuthService.cs").await;
        let range = find_csharp_range(&tree, &source, "Decode");
        let cm_lang = crate::testing::grammar("c_sharp");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("Decode"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn csharp_static_method() {
        let (tree, source) = parse_csharp_fixture("AuthService.cs").await;
        let range = find_csharp_range(&tree, &source, "CreateDefault");
        let cm_lang = crate::testing::grammar("c_sharp");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("CreateDefault"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    // --- Dart tests ---

    async fn parse_dart_fixture(name: &str) -> (Tree, String) {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../tests/fixtures/dart/{name}"));
        let mut parser = Parser::new(CodemarkLang::Dart).unwrap();
        let provider = crate::vfs::LocalFileProvider;
        parser.parse_file(&fixture, &provider).await.unwrap()
    }

    #[tokio::test]
    async fn dart_top_level_function() {
        let (tree, source) = parse_dart_fixture("auth_service.dart").await;
        // function_signature has the name
        let offset = source.find("createDefaultAuthService").unwrap();
        let range = (offset, offset + 10);
        let cm_lang = CodemarkLang::Dart;
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("createDefaultAuthService"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    #[tokio::test]
    async fn dart_class_method() {
        let (tree, source) = parse_dart_fixture("auth_service.dart").await;
        let offset = source.find("Claims _decode").unwrap();
        let range = (offset, offset + 10);
        let cm_lang = CodemarkLang::Dart;
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert!(!matches.is_empty(), "query:\n{}", result.query);
    }

    #[tokio::test]
    async fn dart_enum() {
        let (tree, source) = parse_dart_fixture("auth_service.dart").await;
        let offset = source.find("enum AuthError").unwrap();
        let range = (offset, offset + 10);
        let cm_lang = CodemarkLang::Dart;
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();
        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(result.target_name.as_deref(), Some("AuthError"));
        let matches = matcher::run_query(&result.query, &tree, source.as_bytes(), &lang).unwrap();
        assert_eq!(matches.len(), 1, "query:\n{}", result.query);
    }

    // --- Range precision tests: method range should target method, not class ---

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn swift_exact_range_targets_method_not_class() {
        let (tree, source) = parse_fixture("auth_service.swift").await;
        let cm_lang = crate::testing::grammar("swift");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        // Get the exact byte range of validateToken
        let range = find_function_byte_range(&tree, &source, "validateToken");

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(
            result.target_node_type, "function_declaration",
            "should target function_declaration, not class_declaration"
        );
        assert_eq!(result.target_name.as_deref(), Some("validateToken"));
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn rust_exact_range_targets_method_not_impl() {
        let (tree, source) = parse_rust_fixture("auth_service.rs").await;
        let cm_lang = crate::testing::grammar("rust");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let range = find_rust_function_byte_range(&tree, &source, "decode");

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(
            result.target_node_type, "function_item",
            "should target function_item, not impl_item"
        );
        assert_eq!(result.target_name.as_deref(), Some("decode"));
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn ts_exact_range_targets_method_not_class() {
        let (tree, source) = parse_ts_fixture("auth_service.ts").await;
        let cm_lang = crate::testing::grammar("typescript");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let range = find_ts_function_byte_range(&tree, &source, "validateToken");

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(
            result.target_node_type, "method_definition",
            "should target method_definition, not class_declaration"
        );
        assert_eq!(result.target_name.as_deref(), Some("validateToken"));
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn py_exact_range_targets_method_not_class() {
        let (tree, source) = parse_py_fixture("auth_service.py").await;
        let cm_lang = crate::testing::grammar("python");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let range = find_py_function_byte_range(&tree, &source, "validate_token");

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(
            result.target_node_type, "function_definition",
            "should target function_definition, not class_definition"
        );
        assert_eq!(result.target_name.as_deref(), Some("validate_token"));
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn go_exact_range_targets_method() {
        let (tree, source) = parse_go_fixture("auth_service.go").await;
        let cm_lang = crate::testing::grammar("go");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let range = find_go_function_range(&tree, &source, "ValidateToken");

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(
            result.target_node_type, "method_declaration",
            "should target method_declaration"
        );
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn java_exact_range_targets_method_not_class() {
        let (tree, source) = parse_java_fixture("AuthService.java").await;
        let cm_lang = crate::testing::grammar("java");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let range = find_java_range(&tree, &source, "validateToken");

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();
        assert_eq!(
            result.target_node_type, "method_declaration",
            "should target method_declaration, not class_declaration"
        );
        assert_eq!(result.target_name.as_deref(), Some("validateToken"));
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn single_line_inside_method_targets_anchored_declaration() {
        // A single line inside a method should target the enclosing method
        let (tree, source) = parse_rust_fixture("auth_service.rs").await;
        let cm_lang = crate::testing::grammar("rust");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        // Line 50 is inside the decode function body
        let line_50_start = source.lines().take(49).map(|l: &str| l.len() + 1).sum::<usize>();
        let line_50_end = line_50_start + source.lines().nth(49).unwrap_or("").len();

        let result =
            generate_query(&tree, source.as_bytes(), (line_50_start, line_50_end), &lang, profile)
                .unwrap();
        assert_eq!(
            result.target_node_type, "block",
            "single line inside method should target the tightest node (block)"
        );
    }

    // --- Sticky capture tests ---

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn generated_query_includes_sticky_captures() {
        let (tree, source) = parse_fixture("auth_service.swift").await;
        let range = find_function_byte_range(&tree, &source, "validateToken");
        let cm_lang = crate::testing::grammar("swift");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();

        // Query should contain @sticky.class and @sticky.function (Swift uses function_declaration for both)
        assert!(
            result.query.contains("@sticky.class"),
            "query should have @sticky.class:\n{}",
            result.query
        );
        assert!(
            result.query.contains("@sticky.function"),
            "query should have @sticky.function:\n{}",
            result.query
        );
    }

    #[tokio::test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    async fn generated_query_for_nested_class_has_sticky_captures() {
        let (tree, source) = parse_ts_fixture("auth_service.ts").await;
        let range = find_ts_function_byte_range(&tree, &source, "validateToken");
        let cm_lang = crate::testing::grammar("typescript");
        let lang = cm_lang.tree_sitter_language();
        let profile = cm_lang.profile();

        let result = generate_query(&tree, source.as_bytes(), range, &lang, profile).unwrap();

        // Query should contain @sticky.class and @sticky.method (TypeScript distinguishes these)
        assert!(
            result.query.contains("@sticky.class"),
            "query should have @sticky.class:\n{}",
            result.query
        );
        assert!(
            result.query.contains("@sticky.method"),
            "query should have @sticky.method:\n{}",
            result.query
        );
    }
}
