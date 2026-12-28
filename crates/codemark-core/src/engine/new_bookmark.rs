//! Creating a bookmark from code already in memory.
//!
//! The CLI's `add` reads the file from disk; a front end that is showing the
//! code (the TUI's preview, possibly of a linked worktree) creates the
//! bookmark from that text instead, so the bookmark targets exactly what the
//! user saw.

use crate::engine::bookmark::{Bookmark, BookmarkHealth, Resolution, ResolutionMethod};
use crate::engine::{breadcrumbs, hash};
use crate::error::{Error, Result};
use crate::git::checkout::{Checkout, Worktrees};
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
    /// The linked worktree's branch when `source` came from one, so the
    /// bookmark keeps opening there rather than in the main checkout.
    pub branch: Option<String>,
    /// The collection the bookmark is for: a fork of the same code that it
    /// already owns is reused, as the CLI's `add --collection` does.
    pub collection: Option<&'a str>,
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
/// first resolution. An identical bookmark (same repo, file and query), or
/// the collection's fork of it, is reused rather than duplicated, as the
/// CLI's `add` does.
///
/// Errors with [`Error::AmbiguousQuery`] when the reusable bookmark is a
/// look-alike of this code told apart only by content: its id would point
/// at other code.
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
        branch: new.branch.clone(),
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
    // The bookmark, its placeholder resolution and the detailed one replacing
    // it commit together: a failure must not leave a reusable bookmark with
    // only the placeholder (a retry would reuse it and skip the replacement).
    let conn = db.conn();
    let owns_txn = conn.is_autocommit();
    if owns_txn {
        // IMMEDIATE: the fork lookup reads before the insert writes, and a
        // deferred transaction couldn't upgrade if another connection
        // committed in between (SQLITE_BUSY_SNAPSHOT, without waiting).
        conn.execute_batch("BEGIN IMMEDIATE")?;
    }
    let written = (|| -> Result<(String, bool)> {
        let fork = match new.collection {
            Some(name) => db.find_fork_in_collection(name, new.file_path, &bookmark.query)?,
            None => None,
        };
        let id = match fork {
            Some(id) => id,
            None => db.insert_bookmark(&bookmark)?,
        };
        let is_new = id == bookmark.id;
        if !is_new {
            refuse_look_alike(db, &id, &content_hash, match_count)?;
            refuse_other_checkout(db, &id, new.branch.as_deref(), new.collection.is_some())?;
        }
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
                resolved_at: now.clone(),
                health: BookmarkHealth::Active,
                commit_hash: new.commit_hash.clone(),
                method: ResolutionMethod::Exact,
                match_count: Some(match_count as i32),
                file_path: Some(new.file_path.to_string()),
                byte_range: Some(format!("{start}-{end}")),
                line_range: Some(format!("{}-{}", lines.0 + 1, lines.1 + 1)),
                content_hash: Some(content_hash.clone()),
                headline: None,
                snapshot: Some(text.to_string()),
                breadcrumbs: (!crumbs.is_empty())
                    .then(|| serde_json::to_string(&crumbs).ok())
                    .flatten(),
                is_dirty: new.is_dirty,
            };
            // `insert_bookmark` pointed the bookmark at a placeholder resolution
            // with the same timestamp: replace it rather than keep both.
            db.replace_current_resolution(&resolution)?;
        }

        Ok((id, is_new))
    })();
    if owns_txn {
        match &written {
            Ok(_) => conn.execute_batch("COMMIT")?,
            Err(_) => {
                let _ = conn.execute_batch("ROLLBACK");
            }
        }
    }
    let (id, is_new) = written?;

    Ok(CreatedBookmark { id, is_new, byte_range: generated.byte_range, lines })
}

/// A reused bookmark must be this code, not a look-alike sharing its query
/// (the generator accepts several matches when content tells them apart).
fn refuse_look_alike(
    db: &Database,
    existing_id: &str,
    content_hash: &str,
    match_count: usize,
) -> Result<()> {
    if match_count <= 1 {
        return Ok(());
    }
    let Some(existing) = db.get_bookmark(existing_id)? else { return Ok(()) };
    if existing.content_hash.as_deref().is_none_or(|h| h == content_hash) {
        return Ok(());
    }
    tracing::debug!(target: "codemark::db", %existing_id, match_count, "reusable bookmark is a look-alike");
    Err(Error::AmbiguousQuery(format!(
        "bookmark {existing_id} already uses the same query for a look-alike of this code, \
         told apart only by content. Bookmark it with `codemark add --query` and a query \
         unique to this code."
    )))
}

/// Code must not reuse a bookmark that opens in another checkout: read from
/// linked worktree `branch` (`None`: the main checkout), the reused bookmark
/// has to open there too. Outside a collection (whose branch picks the
/// checkout) a bookmark opens where its own `branch` or its collections put
/// it; when that is another checkout, refuse rather than change the shared
/// row's branch, which would move it for everyone else holding it.
///
/// Both directions matter: a worktree reusing a main-checkout bookmark would
/// read main's code, and the main checkout reusing a worktree's bookmark (a
/// bookmark added there records the worktree's branch) would keep opening
/// the worktree's code.
pub fn refuse_other_checkout(
    db: &Database,
    existing_id: &str,
    branch: Option<&str>,
    in_collection: bool,
) -> Result<()> {
    if in_collection {
        return Ok(());
    }
    let Some(existing) = db.get_bookmark(existing_id)? else { return Ok(()) };
    let opens_in = Worktrees::for_db(db.path()).checkout_for_bookmark(db, &existing);
    let same = match (&opens_in, branch) {
        (Checkout::Main, None) => true,
        (Checkout::Worktree { branch: b, .. }, Some(branch)) => b == branch,
        _ => false,
    };
    if same {
        return Ok(());
    }
    tracing::debug!(target: "codemark::db", %existing_id, ?branch, opens_in = ?opens_in.branch(), "reusable bookmark opens in another checkout");
    let here = match branch {
        Some(branch) => format!("the `{branch}` worktree"),
        None => "the main checkout".to_string(),
    };
    let there = match opens_in.branch() {
        Some(other) => format!("`{other}`"),
        None => "the main checkout".to_string(),
    };
    Err(Error::Input(format!(
        "this code is already bookmarked ({existing_id}), opening in {there}, not {here}; \
         use that bookmark from there, or add this one to a collection"
    )))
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
            branch: None,
            collection: None,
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
        let history = db.list_resolutions(&created.id, 10).unwrap();
        assert_eq!(history.len(), 1, "the placeholder is replaced, not kept beside it");
        assert_eq!(stored.current_resolution_id.as_deref(), Some(history[0].id.as_str()));
        assert_eq!(history[0].line_range.as_deref(), Some("5-7"));

        let again = create_from_source(&db, &new_bookmark(&rust, range)).unwrap();
        assert_eq!(again.id, created.id);
        assert!(!again.is_new);
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_worktree_does_not_reuse_a_bookmark_opening_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let rust = grammar("rust");
        let two = SOURCE.find("fn two").unwrap();
        let range = (two, SOURCE.len() - 1);
        create_from_source(&db, &new_bookmark(&rust, range)).unwrap();
        let from_worktree =
            NewBookmark { branch: Some("feature".into()), ..new_bookmark(&rust, range) };
        let err = create_from_source(&db, &from_worktree).unwrap_err();
        assert!(matches!(err, Error::Input(_)), "{err:?}");
    }

    fn plain_bookmark(id: &str, query: &str, branch: Option<&str>) -> Bookmark {
        Bookmark {
            id: id.to_string(),
            query: query.to_string(),
            language: "rust".to_string(),
            grammar_source: None,
            forked_from: None,
            branch: branch.map(str::to_string),
            file_path: "src/a.rs".to_string(),
            content_hash: None,
            commit_hash: None,
            health: BookmarkHealth::Active,
            resolution_method: None,
            last_resolved_at: None,
            stale_since: None,
            created_at: "2026-12-28T00:00:00Z".to_string(),
            created_by: None,
            current_resolution_id: None,
            repo_id: None,
            tags: Vec::new(),
            annotations: Vec::new(),
            comments: Vec::new(),
        }
    }

    #[test]
    fn the_main_checkout_does_not_reuse_a_worktree_bookmark() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        db.insert_bookmark(&plain_bookmark("in-feature", "(x) @target", Some("feature"))).unwrap();
        // `feature` is checked out nowhere here, so it doesn't open in main.
        let err = refuse_other_checkout(&db, "in-feature", None, false).unwrap_err();
        assert!(err.to_string().contains("not the main checkout"), "{err}");
        // A collection picks the checkout instead.
        assert!(refuse_other_checkout(&db, "in-feature", None, true).is_ok());
        // A main-checkout bookmark is reused from the main checkout.
        db.insert_bookmark(&plain_bookmark("in-main", "(y) @target", None)).unwrap();
        assert!(refuse_other_checkout(&db, "in-main", None, false).is_ok());
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_look_alike_sharing_the_query_is_not_reused() {
        const TWINS: &str =
            "#[cfg(a)]\nfn run() -> u8 {\n    1\n}\n\n#[cfg(b)]\nfn run() -> u8 {\n    2\n}\n";
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let rust = grammar("rust");
        let at = |n: usize| {
            let start = TWINS.match_indices("fn run").nth(n).unwrap().0;
            (start, start + TWINS[start..].find('}').unwrap() + 1)
        };
        let new =
            |range| NewBookmark { source: TWINS, byte_range: range, ..new_bookmark(&rust, range) };
        create_from_source(&db, &new(at(0))).unwrap();
        let err = create_from_source(&db, &new(at(1))).unwrap_err();
        assert!(matches!(err, Error::AmbiguousQuery(_)), "{err:?}");
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn the_collections_fork_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let rust = grammar("rust");
        let two = SOURCE.find("fn two").unwrap();
        let range = (two, SOURCE.len() - 1);
        let original = create_from_source(&db, &new_bookmark(&rust, range)).unwrap();
        let mut fork = db.get_bookmark(&original.id).unwrap().unwrap();
        fork.id = "fork".into();
        fork.forked_from = Some(original.id.clone());
        db.insert_bookmark(&fork).unwrap();
        let collection = crate::engine::bookmark::Collection {
            id: "col".into(),
            name: "tour".into(),
            description: None,
            visibility: crate::engine::bookmark::Visibility::Private,
            created_at: "2026-01-01T00:00:00Z".into(),
            created_by: None,
            created_branch: None,
            published_at: None,
            published_commit_sha: None,
            repo_url: None,
            repo_id: None,
            status: None,
            health: None,
            health_computed_at: None,
            updated_at: None,
            imported_from_url: None,
            prompt: None,
        };
        db.insert_collection(&collection).unwrap();
        db.add_to_collection("col", &["fork".to_string()]).unwrap();

        let new = NewBookmark { collection: Some("tour"), ..new_bookmark(&rust, range) };
        let reused = create_from_source(&db, &new).unwrap();
        assert_eq!(reused.id, "fork");
        assert!(!reused.is_new);
    }
}
