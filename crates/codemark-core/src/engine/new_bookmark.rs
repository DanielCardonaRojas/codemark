//! Creating a bookmark from code already in memory.
//!
//! The CLI's `add` reads the file from disk; a front end that is showing the
//! code (the TUI's preview, possibly of a linked worktree) creates the
//! bookmark from that text instead, so the bookmark targets exactly what the
//! user saw.

use crate::engine::bookmark::{Bookmark, BookmarkHealth, Resolution, ResolutionMethod};
use crate::engine::{breadcrumbs, hash};
use crate::error::Result;
use crate::parser::languages::{Language, Parser};
use crate::query::{generator, matcher};
use crate::storage::db::Database;

/// What [`create_from_source`] needs to write a bookmark.
#[derive(Debug, Clone)]
pub struct NewBookmark<'a> {
    /// The whole file the bookmark points into.
    pub source: &'a str,
    /// The grammar to parse `source` with.
    pub language: &'a Language,
    /// Repo-relative path of the file.
    pub file_path: &'a str,
    /// Byte range of the code to bookmark.
    pub byte_range: (usize, usize),
    /// Who is creating it.
    pub created_by: &'a str,
    /// The repo the bookmark belongs to (part of the dedup key).
    pub repo_id: Option<String>,
    /// The commit `source` was read at.
    pub commit_hash: Option<String>,
    /// Whether `source` differs from `commit_hash`.
    pub is_dirty: bool,
    /// Resolution history kept per bookmark.
    pub max_resolutions: usize,
}

/// The bookmark [`create_from_source`] wrote (or found).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedBookmark {
    pub id: String,
    /// `false` when an identical bookmark already existed and was reused.
    pub is_new: bool,
    /// Byte range of the bookmarked node in the source.
    pub byte_range: (usize, usize),
    /// 0-indexed, inclusive line range of the bookmarked node.
    pub lines: (usize, usize),
}

/// Generate a query for `new.byte_range`, insert the bookmark and record its
/// first resolution. An identical bookmark (same repo, file and query) is
/// reused rather than duplicated, as the CLI's `add` does.
pub fn create_from_source(db: &Database, new: &NewBookmark<'_>) -> Result<CreatedBookmark> {
    let mut parser = Parser::new(new.language.clone())?;
    // `Parser::new` may fall back to the built-in grammar: record the one that
    // actually parsed, so resolution asks for the same one back.
    let language = parser.codemark_language().clone();
    let tree = parser.parse(new.source.as_bytes())?;
    let ts_language = parser.language().clone();

    let generated = generator::generate_query(
        &tree,
        new.source.as_bytes(),
        new.byte_range,
        &ts_language,
        language.profile(),
    )?;
    let (start, end) = generated.byte_range;
    let text = &new.source[start..end];
    let content_hash = hash::content_hash(text);
    let match_count =
        matcher::run_query(&generated.query, &tree, new.source.as_bytes(), &ts_language)
            .map(|m| m.len())
            .unwrap_or(0);
    let lines = (line_of(new.source, start), line_of(new.source, end.saturating_sub(1).max(start)));

    let now = now_iso();
    let bookmark = Bookmark {
        id: uuid::Uuid::new_v4().to_string(),
        query: generated.query.clone(),
        language: language.to_string(),
        grammar_source: Some(language.identity()),
        forked_from: None,
        branch: None,
        file_path: new.file_path.to_string(),
        content_hash: Some(content_hash.clone()),
        commit_hash: new.commit_hash.clone(),
        health: BookmarkHealth::Active,
        resolution_method: Some(ResolutionMethod::Exact),
        last_resolved_at: Some(now.clone()),
        stale_since: None,
        created_at: now.clone(),
        created_by: Some(new.created_by.to_string()),
        current_resolution_id: None,
        repo_id: new.repo_id.clone(),
        tags: Vec::new(),
        annotations: vec![],
        comments: vec![],
    };
    let id = db.insert_bookmark(&bookmark)?;
    let is_new = id == bookmark.id;
    tracing::debug!(
        target: "codemark::db",
        %id,
        is_new,
        file = %new.file_path,
        node = %generated.target_node_type,
        match_count,
        "bookmark created from source"
    );

    if is_new {
        let crumbs = tree
            .root_node()
            .descendant_for_byte_range(start, end)
            .map(|node| breadcrumbs::extract_breadcrumbs(node, new.source, language.clone(), 3))
            .unwrap_or_default();
        let resolution = Resolution {
            id: uuid::Uuid::new_v4().to_string(),
            bookmark_id: id.clone(),
            resolved_at: now,
            health: BookmarkHealth::Active,
            commit_hash: new.commit_hash.clone(),
            method: ResolutionMethod::Exact,
            match_count: Some(match_count as i32),
            file_path: Some(new.file_path.to_string()),
            byte_range: Some(format!("{start}-{end}")),
            line_range: Some(format!("{}-{}", lines.0 + 1, lines.1 + 1)),
            content_hash: Some(content_hash),
            headline: None,
            snapshot: Some(text.to_string()),
            breadcrumbs: (!crumbs.is_empty())
                .then(|| serde_json::to_string(&crumbs).ok())
                .flatten(),
            is_dirty: new.is_dirty,
        };
        if db.insert_resolution_if_changed(&resolution, new.max_resolutions)? {
            db.update_bookmark_resolution_id(&id, &resolution.id)?;
        }
    }

    Ok(CreatedBookmark { id, is_new, byte_range: generated.byte_range, lines })
}

fn line_of(source: &str, offset: usize) -> usize {
    source.as_bytes()[..offset.min(source.len())].iter().filter(|b| **b == b'\n').count()
}

fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::grammar;

    const SOURCE: &str = "fn one() {\n    let a = 1;\n}\n\nfn two() {\n    let b = 2;\n}\n";

    fn new_bookmark(language: &Language, range: (usize, usize)) -> NewBookmark<'_> {
        NewBookmark {
            source: SOURCE,
            language,
            file_path: "src/lib.rs",
            byte_range: range,
            created_by: "tester",
            repo_id: None,
            commit_hash: None,
            is_dirty: false,
            max_resolutions: 10,
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn creates_a_resolved_bookmark_and_reuses_an_identical_one() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let two = SOURCE.find("fn two").unwrap();
        let range = (two, SOURCE.len() - 1);
        let rust = grammar("rust");

        let created = create_from_source(&db, &new_bookmark(&rust, range)).unwrap();
        assert!(created.is_new);
        assert_eq!(created.lines, (4, 6));
        assert!(SOURCE[created.byte_range.0..created.byte_range.1].starts_with("fn two"));
        let stored = db.get_bookmark(&created.id).unwrap().unwrap();
        assert_eq!(stored.file_path, "src/lib.rs");
        assert!(stored.current_resolution_id.is_some());

        let again = create_from_source(&db, &new_bookmark(&rust, range)).unwrap();
        assert_eq!(again.id, created.id);
        assert!(!again.is_new);
    }
}
