//! The syntect backend: bat's bundled syntax definitions, line by line.

use std::sync::LazyLock;

use ratatui::style::Color;
use syntect::easy::HighlightLines;
use syntect::highlighting::Theme;
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;

use super::HighlightSpan;

/// Load the syntax set from embedded syntect-assets data.
///
/// This is called once at startup via `LazyLock`. The data is bundled
/// at compile time from the syntect-assets package (which sources from
/// the bat project's syntax definitions).
fn load_syntax_set() -> SyntaxSet {
    syntect_assets::assets::HighlightingAssets::from_binary()
        .get_syntax_set()
        .expect("syntect-assets binary data should always contain a valid syntax set")
        .clone()
}

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(load_syntax_set);

pub(super) fn highlight_lines(
    code: &str,
    extension: &str,
    theme: &Theme,
) -> Vec<Vec<HighlightSpan>> {
    let syntax_set = &*SYNTAX_SET;
    let syntax = syntax_set
        .find_syntax_by_extension(extension)
        .unwrap_or_else(|| syntax_set.find_syntax_plain_text());
    let mut h = HighlightLines::new(syntax, theme);
    LinesWithEndings::from(code)
        .map(|line| {
            h.highlight_line(line, syntax_set)
                .unwrap_or_default()
                .into_iter()
                .map(|(style, text)| {
                    let fg = style.foreground;
                    (Color::Rgb(fg.r, fg.g, fg.b), text.trim_end_matches(['\n', '\r']).to_string())
                })
                .collect()
        })
        .collect()
}
