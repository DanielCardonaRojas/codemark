use crate::parser::languages::Language;
use serde::{Deserialize, Serialize};
use tree_sitter::Node;

/// A single breadcrumb entry representing a structural ancestor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Breadcrumb {
    /// The 1-based line number where this ancestor starts.
    pub line: usize,
    /// The text of the first line of this ancestor (e.g. the signature).
    pub text: String,
}

/// Extract breadcrumbs for a node by walking up the AST.
pub fn extract_breadcrumbs(
    target_node: Node,
    source: &str,
    language: Language,
    max_count: usize,
) -> Vec<Breadcrumb> {
    if max_count == 0 {
        return Vec::new();
    }
    let profile = language.profile();
    let whitelist = profile.containers.resolve_kinds(&profile.node_labels);
    let mut breadcrumbs = Vec::new();

    let mut current = target_node.parent();
    while let Some(node) = current {
        if whitelist.iter().any(|k| k == node.kind()) {
            // Extract the full source line to preserve leading indentation
            let start_pos = node.start_position();
            let line_text = source.lines().nth(start_pos.row).unwrap_or("").trim_end();

            // Two whitelisted ancestors can start on the same line when a
            // container wrapper encloses its own spec — Go's `type_declaration`
            // around `type_spec` in `type S struct {`, for instance. The line
            // text is identical, so emitting both would repeat the header and
            // spend two of the `max_count` slots on one level of nesting.
            // Walking child to parent, such a wrapper is the entry just pushed.
            let duplicates_previous =
                breadcrumbs.last().is_some_and(|b: &Breadcrumb| b.line == start_pos.row + 1);

            if !duplicates_previous {
                breadcrumbs
                    .push(Breadcrumb { line: start_pos.row + 1, text: line_text.to_string() });

                if breadcrumbs.len() >= max_count {
                    break;
                }
            }
        }
        current = node.parent();
    }

    // Breadcrumbs were collected from child to parent, so reverse them to get parent to child order
    breadcrumbs.reverse();
    breadcrumbs
}

/// The lines a container spans, for pinning its header while scrolling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerScope {
    /// First line (0-based): the header that gets pinned.
    pub start_line: usize,
    /// Last line (0-based, inclusive).
    pub end_line: usize,
}

/// Every multi-line container in `tree`, in document order (outer before
/// inner), for sticky headers.
///
/// Containers are the profile's [`containers`](crate::parser::profile::Profile::containers),
/// the same whitelist as [`extract_breadcrumbs`]. A single-line container is
/// left out: its header is never off screen while its body is on it. As in
/// the breadcrumb walker, containers starting on the same line keep only the
/// outermost (Go's `type_declaration` around `type_spec`).
pub fn container_scopes(tree: &tree_sitter::Tree, language: &Language) -> Vec<ContainerScope> {
    let profile = language.profile();
    let whitelist = profile.containers.resolve_kinds(&profile.node_labels);
    let mut scopes: Vec<ContainerScope> = Vec::new();
    if whitelist.is_empty() {
        return scopes;
    }

    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if whitelist.iter().any(|k| k == node.kind()) {
            let start = node.start_position();
            let end = node.end_position();
            // A node that ends at column 0 stops at the end of the previous
            // line; its last line is not the one the position names.
            let end_line =
                if end.column == 0 && end.row > start.row { end.row - 1 } else { end.row };
            // Pre-order visits nodes in start order, so a scope on the same
            // line can only be the last one pushed.
            let same_start = scopes.last().is_some_and(|s| s.start_line == start.row);
            if end_line > start.row && !same_start {
                scopes.push(ContainerScope { start_line: start.row, end_line });
            }
        }
        // Pre-order walk: down, else across, else up and across.
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return scopes;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::languages::Parser;

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn container_scopes_nest_in_document_order() {
        let source = "mod auth {\n    impl User {\n        fn validate(&self) {\n            run();\n        }\n\n        fn one() {}\n    }\n}\n";
        let lang = crate::testing::grammar("rust");
        let mut parser = Parser::new(lang.clone()).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();

        let scopes = container_scopes(&tree, &lang);
        // `fn one() {}` fits on one line, so it never needs pinning.
        assert_eq!(
            scopes,
            vec![
                ContainerScope { start_line: 0, end_line: 8 },
                ContainerScope { start_line: 1, end_line: 7 },
                ContainerScope { start_line: 2, end_line: 4 },
            ]
        );
    }

    /// Go's `type_declaration` and `type_spec` start on the same line; only
    /// one header is pinned for them.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn container_scopes_collapse_same_line_wrappers() {
        let source = "package main\n\ntype S struct {\n\tName string\n}\n";
        let lang = crate::testing::grammar("go");
        let mut parser = Parser::new(lang.clone()).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();

        let scopes = container_scopes(&tree, &lang);
        assert_eq!(scopes, vec![ContainerScope { start_line: 2, end_line: 4 }]);
    }

    /// Python bodies end on their last statement, not on a closing brace.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn container_scopes_end_on_the_last_body_line() {
        let source = "class C:\n    def f(self):\n        return 1\n\nx = 1\n";
        let lang = crate::testing::grammar("python");
        let mut parser = Parser::new(lang.clone()).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();

        let scopes = container_scopes(&tree, &lang);
        assert_eq!(
            scopes,
            vec![
                ContainerScope { start_line: 0, end_line: 2 },
                ContainerScope { start_line: 1, end_line: 2 },
            ]
        );
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn test_extract_rust_breadcrumbs() {
        let source = r#"
mod auth {
    impl User {
        fn validate(&self) {
            // target here
        }
    }
}
"#;
        let mut parser = Parser::new(crate::testing::grammar("rust")).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        // Target is the block inside validate
        let target = tree.root_node().descendant_for_byte_range(60, 61).unwrap();

        let bc = extract_breadcrumbs(target, source, crate::testing::grammar("rust"), 3);
        assert_eq!(bc.len(), 3);
        assert_eq!(bc[0].text, "mod auth {");
        assert_eq!(bc[1].text, "    impl User {");
        assert_eq!(bc[2].text, "        fn validate(&self) {");
    }

    /// Go's `type` container label maps to both `type_declaration` and its
    /// child `type_spec`, which start on the same line in `type S struct {`.
    /// Both are whitelisted ancestors, so the walker used to emit the header
    /// twice and burn two breadcrumb slots on one level of nesting.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn test_go_type_header_is_not_repeated() {
        let source = "package main\n\ntype S struct {\n\tName string\n}\n";
        let mut parser = Parser::new(crate::testing::grammar("go")).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        let idx = source.find("Name").unwrap();
        let target = tree.root_node().descendant_for_byte_range(idx, idx + 1).unwrap();

        let bc = extract_breadcrumbs(target, source, crate::testing::grammar("go"), 3);
        assert_eq!(bc, vec![Breadcrumb { line: 3, text: "type S struct {".to_string() }]);
    }

    /// A method inside a Go type must still report both levels: collapsing is
    /// keyed on the line, so it must not swallow a genuinely distinct ancestor.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn test_go_func_inside_type_keeps_both_levels() {
        let source =
            "package main\n\ntype S struct{}\n\nfunc (s S) Name() string {\n\treturn \"\"\n}\n";
        let mut parser = Parser::new(crate::testing::grammar("go")).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        let idx = source.find("return").unwrap();
        let target = tree.root_node().descendant_for_byte_range(idx, idx + 1).unwrap();

        let bc = extract_breadcrumbs(target, source, crate::testing::grammar("go"), 3);
        assert_eq!(bc.len(), 1, "unexpected trail: {bc:#?}");
        assert_eq!(bc[0].text, "func (s S) Name() string {");
    }

    /// `async def` needs no label of its own: tree-sitter-python parses it as a
    /// `function_definition` with an `async` child, so the existing label already
    /// covers it. The profile used to carry an `async_function_definition` entry
    /// that no node kind ever matched.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn test_python_async_def_is_a_container() {
        let source = "class C:\n    async def fetch(self):\n        return 1\n";
        let mut parser = Parser::new(crate::testing::grammar("python")).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        let idx = source.find("return").unwrap();
        let target = tree.root_node().descendant_for_byte_range(idx, idx + 1).unwrap();

        let bc = extract_breadcrumbs(target, source, crate::testing::grammar("python"), 3);
        assert_eq!(bc.len(), 2, "async def dropped out of the trail: {bc:#?}");
        assert_eq!(bc[0].text, "class C:");
        assert_eq!(bc[1].text, "    async def fetch(self):");
    }

    /// Swift maps both `protocol_declaration` and `protocol_function_declaration`
    /// to the `interface` label, but they sit on different lines, so both are
    /// real breadcrumbs. Guards against the duplicate fix being written as a
    /// label or node-kind exclusion rather than keyed on the line.
    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn test_swift_same_label_on_its_own_line_is_kept() {
        let source = "protocol Shape {\n    func area() -> Double\n}\n";
        let mut parser = Parser::new(crate::testing::grammar("swift")).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        let idx = source.find("Double").unwrap();
        let target = tree.root_node().descendant_for_byte_range(idx, idx + 1).unwrap();

        let bc = extract_breadcrumbs(target, source, crate::testing::grammar("swift"), 3);
        assert_eq!(bc.len(), 2, "same-line collapsing swallowed a distinct ancestor: {bc:#?}");
        assert_eq!(bc[0].text, "protocol Shape {");
        assert_eq!(bc[1].text, "    func area() -> Double");
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn test_extract_swift_breadcrumbs() {
        let source = r#"
class AuthService {
    func login() {
        // target
    }
}
"#;
        let mut parser = Parser::new(crate::testing::grammar("swift")).unwrap();
        let tree = parser.parse(source.as_bytes()).unwrap();
        let target = tree.root_node().descendant_for_byte_range(45, 46).unwrap();

        let bc = extract_breadcrumbs(target, source, crate::testing::grammar("swift"), 3);
        assert_eq!(bc.len(), 2);
        assert_eq!(bc[0].text, "class AuthService {");
        assert_eq!(bc[1].text, "    func login() {");
    }
}
