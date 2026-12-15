//! Bridge from tree-sitter capture names to TextMate scopes.
//!
//! Highlight queries name their captures with the dotted conventions shared by
//! Neovim, Helix and tree-sitter's own CLI (`@function.call`,
//! `@punctuation.bracket`, ...). Our themes are TextMate themes keyed by
//! scopes, so each recognized capture name maps to the scope a TextMate grammar
//! would give the same token, and the theme resolves its color.
//!
//! [`HighlightConfiguration::configure`](tree_sitter_highlight::HighlightConfiguration::configure)
//! matches a capture to the longest recognized name whose parts it contains, so
//! `@function.method.call` falls back to `function.method` and then `function`.
//! Captures matching nothing (`@spell`, private `@_name`) stay uncolored.
//!
//! A capture may list several scopes: the first one the theme colors (other
//! than its default foreground) wins. Themes leave many scopes unstyled
//! (`entity.name.type`, `variable.parameter`, ...), and a fallback from a
//! neighboring hierarchy keeps the token visible.

/// `(capture name, TextMate scopes in preference order)` pairs. The index of a
/// pair is the [`Highlight`](tree_sitter_highlight::Highlight) value
/// tree-sitter reports.
pub(super) const CAPTURE_SCOPES: &[(&str, &[&str])] = &[
    ("attribute", &["entity.other.attribute-name"]),
    ("boolean", &["constant.language.boolean"]),
    ("character", &["constant.character"]),
    ("character.special", &["constant.character.escape"]),
    ("comment", &["comment"]),
    ("comment.documentation", &["comment.block.documentation"]),
    ("constant", &["constant.other"]),
    ("constant.builtin", &["constant.language"]),
    ("constant.macro", &["constant.other.placeholder"]),
    ("constructor", &["entity.name.function.constructor", "support.class"]),
    ("function", &["entity.name.function"]),
    ("function.builtin", &["support.function.builtin"]),
    ("function.call", &["support.function", "entity.name.function"]),
    ("function.macro", &["entity.name.function.preprocessor"]),
    ("function.method", &["entity.name.function.method"]),
    ("keyword", &["keyword"]),
    ("keyword.conditional", &["keyword.control.conditional"]),
    ("keyword.control", &["keyword.control"]),
    ("keyword.directive", &["keyword.other.directive"]),
    ("keyword.exception", &["keyword.control.exception"]),
    ("keyword.function", &["storage.type.function"]),
    ("keyword.import", &["keyword.control.import"]),
    ("keyword.operator", &["keyword.operator"]),
    ("keyword.repeat", &["keyword.control.loop"]),
    ("keyword.return", &["keyword.control.return"]),
    ("keyword.storage", &["storage.modifier"]),
    ("keyword.type", &["storage.type"]),
    ("label", &["entity.name.label"]),
    ("module", &["entity.name.namespace", "entity.name.type", "support.type"]),
    ("namespace", &["entity.name.namespace", "entity.name.type", "support.type"]),
    ("number", &["constant.numeric"]),
    ("number.float", &["constant.numeric.float"]),
    ("operator", &["keyword.operator"]),
    ("property", &["variable.other.property"]),
    ("punctuation", &["punctuation"]),
    ("punctuation.bracket", &["punctuation.section.brackets"]),
    ("punctuation.delimiter", &["punctuation.separator"]),
    ("punctuation.special", &["punctuation.definition"]),
    ("string", &["string.quoted"]),
    ("string.escape", &["constant.character.escape"]),
    ("string.regexp", &["string.regexp"]),
    ("string.special", &["string.other"]),
    ("tag", &["entity.name.tag"]),
    ("tag.attribute", &["entity.other.attribute-name"]),
    ("type", &["entity.name.type", "support.type", "storage.type"]),
    ("type.builtin", &["support.type", "storage.type"]),
    ("variable", &["variable.other"]),
    ("variable.builtin", &["variable.language"]),
    ("variable.member", &["variable.other.member", "variable.other.property"]),
    ("variable.parameter", &["variable.parameter", "entity.name.label"]),
];

/// The recognized capture names, in [`CAPTURE_SCOPES`] order.
pub(super) fn capture_names() -> Vec<&'static str> {
    CAPTURE_SCOPES.iter().map(|(name, _)| *name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use syntect::parsing::Scope;

    #[test]
    fn every_scope_parses() {
        for (name, scopes) in CAPTURE_SCOPES {
            assert!(!scopes.is_empty(), "{name}: no scopes");
            for scope in *scopes {
                assert!(Scope::new(scope).is_ok(), "{name}: bad scope {scope:?}");
            }
        }
    }

    #[test]
    fn capture_names_are_unique() {
        let mut names = capture_names();
        names.sort_unstable();
        let len = names.len();
        names.dedup();
        assert_eq!(names.len(), len);
    }
}
