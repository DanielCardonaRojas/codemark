//! Tag names and the tag registry's value types.
//!
//! Tags form one case-insensitive namespace shared by bookmarks and
//! collections. Every write path stores the [`normalize_tag`] form, so `Auth`
//! and `auth` are the same tag. The registry (the local `tags` table, see
//! `Database::ensure_tag_registry_on`) lets a tag outlive its last use, so
//! removing it from a collection never deletes it.

use serde::Serialize;

use crate::error::{Error, Result};

/// `added_by` marker for collection tags derived from bookmark tags at
/// snapshot time. They are never authored, so they are never registered.
pub const AUTO_TAG_AUTHOR: &str = "__auto__";

/// The stored form of a tag: trimmed and lowercased.
///
/// Lenient on purpose: it is applied on every write, including tags arriving
/// from packs written by older clients, so it never rejects anything. Use
/// [`validate_tag_name`] for names a person or agent just typed.
pub fn normalize_tag(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// Normalize a user-supplied tag name and reject names that can't be a tag:
/// empty, or containing whitespace or control characters.
pub fn validate_tag_name(raw: &str) -> Result<String> {
    let name = normalize_tag(raw);
    if name.is_empty() {
        return Err(Error::Input("tag name cannot be empty".to_string()));
    }
    if name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(Error::Input(format!(
            "invalid tag name '{}': tags cannot contain whitespace",
            raw.trim()
        )));
    }
    Ok(name)
}

/// A registered tag and how many collections and bookmarks use it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TagInfo {
    pub name: String,
    pub created_at: String,
    pub created_by: Option<String>,
    /// Collections the tag is applied to.
    pub collections: usize,
    /// Bookmarks the tag is applied to.
    pub bookmarks: usize,
}

impl TagInfo {
    /// Whether nothing uses the tag (it exists only in the registry).
    pub fn is_unused(&self) -> bool {
        self.collections == 0 && self.bookmarks == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_trims_and_lowercases() {
        assert_eq!(normalize_tag("  Auth "), "auth");
        assert_eq!(normalize_tag("ÑANDÚ"), "ñandú");
        assert_eq!(normalize_tag("   "), "");
    }

    #[test]
    fn validate_accepts_and_normalizes() {
        assert_eq!(validate_tag_name(" Feature:Auth ").unwrap(), "feature:auth");
        assert_eq!(validate_tag_name("needs-review").unwrap(), "needs-review");
    }

    #[test]
    fn validate_rejects_empty_and_whitespace() {
        assert!(validate_tag_name("").is_err());
        assert!(validate_tag_name("   ").is_err());
        assert!(validate_tag_name("two words").is_err());
        assert!(validate_tag_name("tab\there").is_err());
    }
}
