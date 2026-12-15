//! The tree-sitter backend: parse the whole source, run the language's
//! highlights query, color captures through the TextMate theme.

use std::cell::RefCell;
use std::sync::LazyLock;

use ratatui::style::Color;
use syntect::highlighting::{Highlighter as ThemeHighlighter, Theme};
use syntect::parsing::Scope;
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

use super::scopes::{CAPTURE_SCOPES, capture_names};
use super::{HighlightSpan, QUERY_EXTENSION};

/// Highlights query for tree-sitter queries; see the file header for how it
/// differs from the grammar's own.
const QUERY_HIGHLIGHTS: &str = include_str!("queries/query-highlights.scm");

/// A language the tree-sitter backend highlights.
struct Registered {
    extensions: &'static [&'static str],
    config: HighlightConfiguration,
}

/// Every language highlighted by tree-sitter. A language whose query fails to
/// compile is logged and left to syntect.
static REGISTRY: LazyLock<Vec<Registered>> = LazyLock::new(|| {
    let mut registry = Vec::new();
    match HighlightConfiguration::new(
        tree_sitter_tsquery::LANGUAGE.into(),
        "query",
        QUERY_HIGHLIGHTS,
        "",
        "",
    ) {
        Ok(mut config) => {
            config.configure(&capture_names());
            registry.push(Registered { extensions: &[QUERY_EXTENSION], config });
        }
        Err(err) => tracing::error!(
            target: "codemark::highlight",
            error = %err,
            "tree-sitter query highlights failed to compile; using syntect",
        ),
    }
    registry
});

thread_local! {
    /// Reused per thread, as tree-sitter-highlight recommends: it owns the
    /// parser and query cursors.
    static HIGHLIGHTER: RefCell<Highlighter> = RefCell::new(Highlighter::new());
}

fn config_for(extension: &str) -> Option<&'static HighlightConfiguration> {
    REGISTRY.iter().find(|r| r.extensions.contains(&extension)).map(|r| &r.config)
}

/// `None` when `extension` has no tree-sitter configuration or highlighting
/// failed; the caller then falls back to syntect.
pub(super) fn highlight_lines(
    code: &str,
    extension: &str,
    theme: &Theme,
) -> Option<Vec<Vec<HighlightSpan>>> {
    let config = config_for(extension)?;
    let runs = HIGHLIGHTER.with_borrow_mut(|highlighter| highlight_runs(highlighter, config, code));
    let runs = match runs {
        Ok(runs) => runs,
        Err(err) => {
            tracing::warn!(
                target: "codemark::highlight",
                extension,
                error = %err,
                "tree-sitter highlighting failed; using syntect",
            );
            return None;
        }
    };
    tracing::trace!(target: "codemark::highlight", extension, runs = runs.len(), "tree-sitter highlight");
    Some(split_lines(code, &runs, &palette(theme)))
}

/// A byte range of the source and the highlight (index into
/// [`CAPTURE_SCOPES`]) covering it, if any. Runs are contiguous and ordered.
type Run = (usize, usize, Option<usize>);

fn highlight_runs(
    highlighter: &mut Highlighter,
    config: &HighlightConfiguration,
    code: &str,
) -> Result<Vec<Run>, tree_sitter_highlight::Error> {
    let mut runs = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for event in highlighter.highlight(config, code.as_bytes(), None, |_| None)? {
        match event? {
            HighlightEvent::HighlightStart(h) => stack.push(h.0),
            HighlightEvent::HighlightEnd => {
                stack.pop();
            }
            HighlightEvent::Source { start, end } => runs.push((start, end, stack.last().copied())),
        }
    }
    Ok(runs)
}

/// Colors for the theme's default text and each [`CAPTURE_SCOPES`] entry.
struct Palette {
    default: Color,
    captures: Vec<Color>,
}

fn palette(theme: &Theme) -> Palette {
    let highlighter = ThemeHighlighter::new(theme);
    let rgb = |c: syntect::highlighting::Color| Color::Rgb(c.r, c.g, c.b);
    let default = highlighter.get_default().foreground;
    let color_of = |scope: &str| {
        let scope = Scope::new(scope).expect("CAPTURE_SCOPES holds valid scopes");
        highlighter.style_for_stack(&[scope]).foreground
    };
    let captures = CAPTURE_SCOPES
        .iter()
        .map(|(_, scopes)| {
            // The first scope the theme colors; the last one otherwise.
            let mut colors = scopes.iter().map(|s| color_of(s));
            let last = colors.next_back();
            rgb(colors.find(|c| *c != default).or(last).unwrap_or(default))
        })
        .collect();
    Palette { default: rgb(default), captures }
}

/// Cut the runs into per-line spans. Lines split like
/// [`syntect::util::LinesWithEndings`]; `\n` / `\r\n` endings are dropped.
fn split_lines(code: &str, runs: &[Run], palette: &Palette) -> Vec<Vec<HighlightSpan>> {
    let mut lines = Vec::new();
    let mut run_idx = 0;
    let mut line_start = 0;
    for piece in code.split_inclusive('\n') {
        let line_end = line_start + piece.trim_end_matches(['\n', '\r']).len();
        let mut spans = Vec::new();
        // Skip runs that end before this line (line endings, mostly).
        while run_idx < runs.len() && runs[run_idx].1 <= line_start {
            run_idx += 1;
        }
        let mut i = run_idx;
        while i < runs.len() && runs[i].0 < line_end {
            let (start, end, highlight) = runs[i];
            let (start, end) = (start.max(line_start), end.min(line_end));
            if start < end {
                let color = highlight.map_or(palette.default, |h| palette.captures[h]);
                spans.push((color, code[start..end].to_string()));
            }
            i += 1;
        }
        lines.push(spans);
        line_start += piece.len();
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_highlights_compile() {
        assert!(
            config_for(QUERY_EXTENSION).is_some(),
            "vendored query-highlights.scm must compile against tree-sitter-tsquery",
        );
    }

    #[test]
    fn scheme_stays_on_syntect() {
        assert!(config_for("scm").is_none());
    }

    #[test]
    fn capture_sigil_shares_the_capture_color() {
        let theme = crate::theme::default_theme();
        let lines = highlight_lines("(identifier) @name\n", QUERY_EXTENSION, &theme).unwrap();
        assert!(lines[0].iter().any(|(_, t)| t == "@name"), "{lines:?}");
    }

    /// Node names, fields and captures stay distinguishable under every
    /// bundled RGB theme, not just the default. (The `ansi` / `base16` themes
    /// encode palette indices, not colors, so they are skipped.)
    #[test]
    fn query_parts_are_colored_under_every_theme() {
        let registry = crate::theme::ThemeRegistry::new();
        for name in registry.available() {
            if name.starts_with("ansi") || name.starts_with("base16") {
                continue;
            }
            let theme = registry.resolve(&name);
            let lines =
                highlight_lines("(call function: (identifier) @fn)\n", QUERY_EXTENSION, &theme)
                    .unwrap();
            let color = |text: &str| lines[0].iter().find(|(_, t)| t == text).unwrap().0;
            let (node, field, capture) = (color("call"), color("function"), color("@fn"));
            assert_ne!(node, capture, "theme {name}: node and capture share a color");
            assert_ne!(field, capture, "theme {name}: field and capture share a color");
        }
    }
}
