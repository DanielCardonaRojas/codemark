//! Internal routes: `codemark://` links that name something in the database.
//!
//! Markdown (collection overviews, notes, comments) renders ordinary links; a
//! link whose URL uses the `codemark` scheme names a bookmark or collection
//! instead of a web page. The TUI follows them (focus with `n` / `N`, then
//! `Enter`, or click) by navigating rather than opening the system browser;
//! everything else (the CLI, agents, templates) uses this module to build
//! and recognize the same URLs.
//!
//! A route names *what* to show, never *where*: the TUI's navigator decides
//! that from the context the link was followed in. A bookmark link inside a
//! collection opens that collection's step, so the same link works in a
//! collection overview, a bookmark's notes or a comment, and survives steps
//! being reordered.
//!
//! | Route | Shows |
//! |-------|-------|
//! | `codemark://bookmark/<id>` | the bookmark (its step, inside a collection) |
//! | `codemark://collection/<id>` | the collection's overview |
//!
//! `<id>` is a full id or a unique prefix (at least the 8 characters the
//! templates print), matched the way the CLI matches ids. Links that are
//! stored (e.g. a collection linking a related collection) should use the
//! full id: a prefix can become ambiguous as the database grows.
//!
//! Ids are local to a database: pack import mints fresh ones, so a stored
//! route only resolves in the database it was created in.

use std::fmt;

/// The URL scheme of internal routes.
pub const SCHEME: &str = "codemark";

/// A place in the TUI a `codemark://` link navigates to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// A bookmark, by full id or unique id prefix.
    Bookmark(String),
    /// A collection, by full id or unique id prefix.
    Collection(String),
}

impl Route {
    /// Whether `url` uses the internal `codemark:` scheme, i.e. should be
    /// routed inside the TUI (even if it then fails to parse) rather than
    /// handed to the system browser.
    pub fn is_internal(url: &str) -> bool {
        url.split_once(':').is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case(SCHEME))
    }

    /// Parse a `codemark://<kind>/<id>` URL. A trailing slash, query or
    /// fragment is ignored. Returns `None` for other schemes, unknown kinds
    /// and malformed ids.
    pub fn parse(url: &str) -> Option<Self> {
        let (scheme, rest) = url.trim().split_once("://")?;
        if !scheme.eq_ignore_ascii_case(SCHEME) {
            return None;
        }
        let path = rest.split(['?', '#']).next().unwrap_or_default().trim_end_matches('/');
        let (kind, id) = path.split_once('/')?;
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return None;
        }
        match kind.to_ascii_lowercase().as_str() {
            "bookmark" => Some(Self::Bookmark(id.to_string())),
            "collection" => Some(Self::Collection(id.to_string())),
            _ => None,
        }
    }

    /// The collection id `url` routes to, if it is a `codemark://collection/`
    /// link.
    pub fn collection_id(url: &str) -> Option<String> {
        match Self::parse(url)? {
            Self::Collection(id) => Some(id),
            Self::Bookmark(_) => None,
        }
    }
}

impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bookmark(id) => write!(f, "{SCHEME}://bookmark/{id}"),
            Self::Collection(id) => write!(f, "{SCHEME}://collection/{id}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bookmark_and_collection_routes() {
        assert_eq!(
            Route::parse("codemark://bookmark/1a2b3c4d"),
            Some(Route::Bookmark("1a2b3c4d".into()))
        );
        assert_eq!(
            Route::parse("codemark://collection/0193f1aa-7c2e-7b4d-9f00-123456789abc"),
            Some(Route::Collection("0193f1aa-7c2e-7b4d-9f00-123456789abc".into()))
        );
    }

    #[test]
    fn ignores_case_trailing_slash_query_and_fragment() {
        let want = Some(Route::Bookmark("1a2b3c4d".into()));
        assert_eq!(Route::parse("CODEMARK://Bookmark/1a2b3c4d/"), want);
        assert_eq!(Route::parse("codemark://bookmark/1a2b3c4d?from=overview"), want);
        assert_eq!(Route::parse("codemark://bookmark/1a2b3c4d#top"), want);
    }

    #[test]
    fn rejects_other_schemes_kinds_and_malformed_ids() {
        for url in [
            "https://bookmark/1a2b3c4d",
            "codemark://tag/rust",
            "codemark://bookmark/",
            "codemark://bookmark",
            "codemark://bookmark/a/b",
            "codemark://bookmark/has space",
            "codemark:bookmark/1a2b3c4d",
        ] {
            assert_eq!(Route::parse(url), None, "{url}");
        }
    }

    #[test]
    fn internal_scheme_detection_covers_malformed_routes() {
        assert!(Route::is_internal("codemark://bookmark/1a2b3c4d"));
        assert!(Route::is_internal("codemark://nope"));
        assert!(Route::is_internal("CodeMark:whatever"));
        assert!(!Route::is_internal("https://example.com"));
        assert!(!Route::is_internal("relative/path.md"));
    }

    #[test]
    fn collection_id_only_matches_collection_routes() {
        assert_eq!(Route::collection_id("codemark://collection/deadbeef"), Some("deadbeef".into()));
        assert_eq!(Route::collection_id("codemark://bookmark/deadbeef"), None);
        assert_eq!(Route::collection_id("https://example.com/collection/deadbeef"), None);
    }

    #[test]
    fn display_round_trips() {
        for route in [Route::Bookmark("1a2b3c4d".into()), Route::Collection("deadbeef".into())] {
            assert_eq!(Route::parse(&route.to_string()), Some(route));
        }
    }
}
