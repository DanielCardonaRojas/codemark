//! Syntax highlighting for [`CodePreview`](super::code_preview::CodePreview).
//!
//! Two backends sit behind [`highlight_lines`]:
//!
//! - **tree-sitter** ([`treesitter`]): languages with a registered
//!   [`HighlightConfiguration`](tree_sitter_highlight::HighlightConfiguration).
//!   Today only tree-sitter queries ([`QUERY_EXTENSION`]).
//! - **syntect** ([`syntect_backend`]): everything else, via bat's bundled
//!   syntax definitions.
//!
//! Tree-sitter is tried first, so languages move over one at a time by
//! registering a configuration; syntect stays the fallback until none need it.
//!
//! Both backends color with the same TextMate [`Theme`]: tree-sitter capture
//! names are mapped to TextMate scopes ([`scopes`]) and resolved through the
//! theme, so every existing theme keeps working while parsing moves off
//! syntect.

mod scopes;
mod syntect_backend;
mod treesitter;

use ratatui::style::Color;
use syntect::highlighting::Theme;

/// Extension the TUI's query previews highlight as: tree-sitter query syntax.
///
/// Deliberately not `scm`: that is also Scheme, so a bookmarked `.scm` file
/// keeps syntect's Lisp highlighting.
pub const QUERY_EXTENSION: &str = "tsq";

/// One colored run of text within a line (no trailing newline).
pub type HighlightSpan = (Color, String);

/// Highlight `code` as the language of `extension`, one entry per line.
///
/// Lines split like [`syntect::util::LinesWithEndings`] (no empty entry after
/// a trailing newline), with line endings removed from the spans.
pub fn highlight_lines(code: &str, extension: &str, theme: &Theme) -> Vec<Vec<HighlightSpan>> {
    if let Some(lines) = treesitter::highlight_lines(code, extension, theme) {
        return lines;
    }
    syntect_backend::highlight_lines(code, extension, theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme() -> Theme {
        crate::theme::default_theme()
    }

    /// The color of the first span whose text is exactly `text`.
    fn color_of(lines: &[Vec<HighlightSpan>], text: &str) -> Color {
        lines
            .iter()
            .flatten()
            .find(|(_, t)| t == text)
            .unwrap_or_else(|| panic!("no span {text:?} in {lines:?}"))
            .0
    }

    const QUERY: &str =
        "; a comment\n(function_item\n  name: (identifier) @name\n  (#eq? @name \"main\"))\n";

    #[test]
    fn query_lines_round_trip_the_source() {
        let lines = highlight_lines(QUERY, QUERY_EXTENSION, &theme());
        let text: Vec<String> =
            lines.iter().map(|l| l.iter().map(|(_, t)| t.as_str()).collect()).collect();
        assert_eq!(text, QUERY.lines().collect::<Vec<_>>());
    }

    #[test]
    fn query_parts_get_distinct_colors() {
        let lines = highlight_lines(QUERY, QUERY_EXTENSION, &theme());
        let comment = color_of(&lines, "; a comment");
        let node = color_of(&lines, "function_item");
        let field = color_of(&lines, "name");
        let capture = color_of(&lines, "@name");
        let string = color_of(&lines, "\"main\"");
        let all = [comment, node, field, capture, string];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b, "expected distinct colors, got {all:?}");
            }
        }
    }

    #[test]
    fn line_count_matches_syntect_splitting() {
        for code in ["", "a", "a\n", "a\nb", "a\n\nb\n", "\n"] {
            let ts = highlight_lines(code, QUERY_EXTENSION, &theme());
            let syn = highlight_lines(code, "txt", &theme());
            assert_eq!(ts.len(), syn.len(), "line count for {code:?}");
        }
    }

    #[test]
    fn crlf_endings_are_stripped() {
        let lines = highlight_lines("(a)\r\n(b)\r\n", QUERY_EXTENSION, &theme());
        assert_eq!(lines.len(), 2);
        for line in &lines {
            assert!(line.iter().all(|(_, t)| !t.contains(['\r', '\n'])));
        }
    }

    #[test]
    fn unregistered_extensions_fall_back_to_syntect() {
        let lines = highlight_lines("fn main() {}\n", "rs", &theme());
        assert_eq!(lines.len(), 1);
        assert!(lines[0].len() > 1, "rust should be tokenized by syntect");
    }
}
