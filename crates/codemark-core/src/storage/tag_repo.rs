//! The tag registry: create, rename, delete and list tags, and apply or remove
//! them on collections.
//!
//! Tags are one case-insensitive namespace shared by bookmarks and
//! collections (see [`crate::engine::tag`]). The `tags` table lets a tag exist
//! with nothing using it, so removing a tag from a collection keeps the tag;
//! only [`Database::delete_tag`] removes it everywhere.

use chrono::Utc;
use rusqlite::Connection;

use crate::engine::tag::{TagInfo, validate_tag_name};
use crate::error::{Error, Result};
use crate::storage::db::Database;

/// Move every bookmark and collection use of tag `old` to `new`, merging with
/// rows that already carry `new` (the primary keys are `(owner, tag)`). A
/// merged row keeps the earlier of the two `added_at` dates, so the tag's
/// first use survives. Touches only the join tables; the registry is the
/// caller's business.
pub(crate) fn retag_rows_on(conn: &Connection, old: &str, new: &str) -> Result<()> {
    for (table, owner) in [("bookmark_tags", "bookmark_id"), ("collection_tags", "collection_id")] {
        conn.execute(
            &format!(
                "INSERT OR IGNORE INTO {table} ({owner}, tag, added_at, added_by)
                 SELECT {owner}, ?2, added_at, added_by FROM {table} WHERE tag = ?1"
            ),
            [old, new],
        )?;
        // Owners that already had `new`: keep the older date.
        conn.execute(
            &format!(
                "UPDATE {table} SET added_at = (
                     SELECT o.added_at FROM {table} o
                     WHERE o.{owner} = {table}.{owner} AND o.tag = ?1)
                 WHERE tag = ?2 AND EXISTS (
                     SELECT 1 FROM {table} o
                     WHERE o.{owner} = {table}.{owner} AND o.tag = ?1
                       AND o.added_at < {table}.added_at)"
            ),
            [old, new],
        )?;
        conn.execute(&format!("DELETE FROM {table} WHERE tag = ?1"), [old])?;
    }
    Ok(())
}

/// Remove every bookmark and collection use of tag `name` (join tables only).
pub(crate) fn remove_tag_rows_on(conn: &Connection, name: &str) -> Result<usize> {
    let mut removed = conn.execute("DELETE FROM bookmark_tags WHERE tag = ?1", [name])?;
    removed += conn.execute("DELETE FROM collection_tags WHERE tag = ?1", [name])?;
    Ok(removed)
}

/// Run `body` in a transaction. Inside a caller's transaction (SQLite can't
/// nest `BEGIN`) it runs in a savepoint instead, so a failure still undoes
/// all of `body`'s writes, and only those.
pub(crate) fn in_txn<T>(conn: &Connection, body: impl FnOnce() -> Result<T>) -> Result<T> {
    in_txn_with(conn, "BEGIN", body)
}

/// [`in_txn`], but taking the write lock up front. For a body that reads
/// before it writes: a deferred transaction can't upgrade its read snapshot
/// once another connection commits, and fails at once instead of waiting
/// out the busy timeout.
pub(crate) fn in_write_txn<T>(conn: &Connection, body: impl FnOnce() -> Result<T>) -> Result<T> {
    in_txn_with(conn, "BEGIN IMMEDIATE", body)
}

fn in_txn_with<T>(conn: &Connection, begin: &str, body: impl FnOnce() -> Result<T>) -> Result<T> {
    if !conn.is_autocommit() {
        conn.execute_batch("SAVEPOINT tag_edit")?;
        let result = body();
        match &result {
            Ok(_) => conn.execute_batch("RELEASE tag_edit")?,
            Err(_) => {
                let _ = conn.execute_batch("ROLLBACK TO tag_edit; RELEASE tag_edit");
            }
        }
        return result;
    }
    conn.execute_batch(begin)?;
    let result = body();
    match &result {
        Ok(_) => conn.execute_batch("COMMIT")?,
        Err(_) => {
            let _ = conn.execute_batch("ROLLBACK");
        }
    }
    result
}

impl Database {
    /// Register a tag without applying it to anything. Returns the stored
    /// (normalized) name and whether it was newly created.
    pub fn create_tag(&self, raw: &str, created_by: Option<&str>) -> Result<(String, bool)> {
        let name = validate_tag_name(raw)?;
        let inserted = self.conn().execute(
            "INSERT OR IGNORE INTO tags (name, created_at, created_by) VALUES (?1, ?2, ?3)",
            rusqlite::params![name, Utc::now().to_rfc3339(), created_by],
        )? > 0;
        tracing::debug!(target: "codemark::db", tag = %name, inserted, "create tag");
        Ok((name, inserted))
    }

    /// Whether a tag is registered.
    pub fn tag_exists(&self, raw: &str) -> Result<bool> {
        let name = crate::engine::tag::normalize_tag(raw);
        Ok(self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM tags WHERE name = ?1)",
            [name],
            |r| r.get(0),
        )?)
    }

    /// Rename a tag everywhere it is used. Renaming onto an existing tag
    /// merges the two. Returns the stored new name.
    pub fn rename_tag(&self, old: &str, new: &str) -> Result<String> {
        let old = crate::engine::tag::normalize_tag(old);
        let new = validate_tag_name(new)?;
        let conn = self.conn();
        in_write_txn(conn, || {
            // Checked inside the transaction so another connection deleting
            // the tag can't turn this into a no-op that still reports success.
            if !self.tag_exists(&old)? {
                return Err(Error::Input(format!("tag '{old}' not found")));
            }
            if old == new {
                return Ok(());
            }
            // Register the target first (keeping the old tag's creation
            // metadata) so the retag triggers find it already present.
            conn.execute(
                "INSERT OR IGNORE INTO tags (name, created_at, created_by)
                 SELECT ?2, created_at, created_by FROM tags WHERE name = ?1",
                [&old, &new],
            )?;
            retag_rows_on(conn, &old, &new)?;
            conn.execute("DELETE FROM tags WHERE name = ?1", [&old])?;
            Ok(())
        })?;
        tracing::debug!(target: "codemark::db", %old, %new, "renamed tag");
        Ok(new)
    }

    /// Delete a tag: unregister it and remove it from every bookmark and
    /// collection. Returns whether the tag existed.
    pub fn delete_tag(&self, raw: &str) -> Result<bool> {
        let name = crate::engine::tag::normalize_tag(raw);
        let conn = self.conn();
        let existed = in_txn(conn, || {
            let mut removed = conn.execute("DELETE FROM tags WHERE name = ?1", [&name])?;
            removed += remove_tag_rows_on(conn, &name)?;
            Ok(removed > 0)
        })?;
        tracing::debug!(target: "codemark::db", tag = %name, existed, "deleted tag");
        Ok(existed)
    }

    /// Every registered tag with how many collections and bookmarks use it,
    /// sorted by name. Unused tags are included with zero counts.
    pub fn list_tags_with_usage(&self) -> Result<Vec<TagInfo>> {
        let mut stmt = self.conn().prepare(
            "SELECT t.name, t.created_at, t.created_by,
                    (SELECT COUNT(*) FROM collection_tags ct WHERE ct.tag = t.name),
                    (SELECT COUNT(*) FROM bookmark_tags bt WHERE bt.tag = t.name)
             FROM tags t
             ORDER BY t.name",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(TagInfo {
                name: row.get(0)?,
                created_at: row.get(1)?,
                created_by: row.get(2)?,
                collections: row.get::<_, i64>(3)? as usize,
                bookmarks: row.get::<_, i64>(4)? as usize,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Ids of the collections a tag is applied to (auto-populated rows
    /// included), e.g. to refresh their embeddings after a rename or delete.
    pub fn collection_ids_with_tag(&self, raw: &str) -> Result<Vec<String>> {
        let name = crate::engine::tag::normalize_tag(raw);
        let mut stmt =
            self.conn().prepare("SELECT collection_id FROM collection_tags WHERE tag = ?1")?;
        let rows = stmt.query_map([name], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Ids of the bookmarks a tag is applied to, e.g. to refresh their
    /// embeddings after a rename or delete.
    pub fn bookmark_ids_with_tag(&self, raw: &str) -> Result<Vec<String>> {
        let name = crate::engine::tag::normalize_tag(raw);
        let mut stmt =
            self.conn().prepare("SELECT bookmark_id FROM bookmark_tags WHERE tag = ?1")?;
        let rows = stmt.query_map([name], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Apply a tag to a collection, registering it if it's new. Returns the
    /// stored name and whether the collection didn't already have it.
    pub fn apply_collection_tag(
        &self,
        collection_id: &str,
        raw: &str,
        added_by: Option<&str>,
    ) -> Result<(String, bool)> {
        let name = validate_tag_name(raw)?;
        let added = self.conn().execute(
            "INSERT OR IGNORE INTO collection_tags (collection_id, tag, added_at, added_by)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![collection_id, name, Utc::now().to_rfc3339(), added_by],
        )? > 0;
        tracing::debug!(target: "codemark::db", collection_id, tag = %name, added, "apply collection tag");
        Ok((name, added))
    }

    /// Apply one edit of a collection's tags in a single transaction, so
    /// either all of it is saved or none of it is.
    ///
    /// `create` are names typed as new tags: validated strictly, and
    /// registered on apply. `apply` are tags picked from the registry: used
    /// by their stored name (which may predate today's naming rules), and the
    /// edit fails if one was renamed or deleted meanwhile rather than quietly
    /// bringing it back. `remove` leaves the tags registered.
    pub fn edit_collection_tags(
        &self,
        collection_id: &str,
        create: &[String],
        apply: &[String],
        remove: &[String],
        added_by: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn();
        in_write_txn(conn, || {
            let insert = |name: &str| -> Result<()> {
                conn.execute(
                    "INSERT OR IGNORE INTO collection_tags (collection_id, tag, added_at, added_by)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![collection_id, name, Utc::now().to_rfc3339(), added_by],
                )?;
                Ok(())
            };
            for raw in create {
                let name = validate_tag_name(raw)?;
                // Registered here, not left to the trigger: it skips rows
                // added by the auto-author marker.
                self.create_tag(&name, added_by)?;
                insert(&name)?;
            }
            for raw in apply {
                let name = crate::engine::tag::normalize_tag(raw);
                if !self.tag_exists(&name)? {
                    return Err(Error::Input(format!("tag '{name}' no longer exists")));
                }
                insert(&name)?;
            }
            for raw in remove {
                self.delete_collection_tag(collection_id, raw)?;
            }
            Ok(())
        })?;
        tracing::debug!(
            target: "codemark::db",
            collection_id,
            created = create.len(),
            applied = apply.len(),
            removed = remove.len(),
            "edited collection tags"
        );
        Ok(())
    }

    /// Remove a tag from a collection. The tag itself stays registered.
    /// Returns whether the collection had it.
    pub fn unapply_collection_tag(&self, collection_id: &str, raw: &str) -> Result<bool> {
        let removed = self.delete_collection_tag(collection_id, raw)?;
        tracing::debug!(target: "codemark::db", collection_id, tag = raw, removed, "unapply collection tag");
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::bookmark::{
        Bookmark, BookmarkHealth, Collection, CollectionTag, ResolutionMethod, Tag,
    };

    fn db() -> Database {
        Database::open_in_memory().unwrap()
    }

    fn collection(db: &Database, name: &str) -> String {
        let c = Collection {
            id: format!("col-{name}"),
            name: name.to_string(),
            description: None,
            visibility: crate::engine::bookmark::Visibility::Private,
            created_at: "2026-04-01T00:00:00Z".to_string(),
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
        db.insert_collection(&c).unwrap();
        c.id
    }

    fn bookmark(db: &Database, file: &str) -> String {
        let bm = Bookmark {
            id: format!("bm-{file}"),
            query: format!("(function_declaration) @target /* {file} */"),
            language: "swift".to_string(),
            grammar_source: None,
            forked_from: None,
            branch: None,
            file_path: file.to_string(),
            content_hash: Some("sha256:abcd1234abcd1234".to_string()),
            commit_hash: Some("abc123".to_string()),
            health: BookmarkHealth::Active,
            resolution_method: Some(ResolutionMethod::Exact),
            last_resolved_at: None,
            stale_since: None,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            created_by: None,
            current_resolution_id: None,
            repo_id: None,
            tags: Vec::new(),
            annotations: Vec::new(),
            comments: vec![],
        };
        db.insert_bookmark(&bm).unwrap()
    }

    fn names(db: &Database) -> Vec<String> {
        db.list_tags_with_usage().unwrap().into_iter().map(|t| t.name).collect()
    }

    fn usage(db: &Database, name: &str) -> (usize, usize) {
        let t = db.list_tags_with_usage().unwrap().into_iter().find(|t| t.name == name).unwrap();
        (t.collections, t.bookmarks)
    }

    #[test]
    fn create_tag_normalizes_and_is_idempotent() {
        let db = db();
        assert_eq!(db.create_tag(" Auth ", Some("user")).unwrap(), ("auth".into(), true));
        assert_eq!(db.create_tag("AUTH", None).unwrap(), ("auth".into(), false));
        assert!(db.create_tag("two words", None).is_err());
        assert_eq!(names(&db), ["auth"]);
        assert!(db.list_tags_with_usage().unwrap()[0].is_unused());
    }

    #[test]
    fn unapplying_the_last_use_keeps_the_tag() {
        let db = db();
        let c = collection(&db, "c");
        assert_eq!(
            db.apply_collection_tag(&c, "Auth", Some("user")).unwrap(),
            ("auth".into(), true)
        );
        assert_eq!(usage(&db, "auth"), (1, 0));
        assert!(db.unapply_collection_tag(&c, "AUTH").unwrap());
        assert_eq!(names(&db), ["auth"]);
        assert_eq!(usage(&db, "auth"), (0, 0));
    }

    #[test]
    fn a_collection_tag_edit_is_all_or_nothing() {
        let db = db();
        let c = collection(&db, "c");
        db.apply_collection_tag(&c, "old", None).unwrap();
        // Stored by an older write path: not a valid name to type today.
        db.conn()
            .execute(
                "INSERT INTO tags (name, created_at) VALUES ('needs review', '2026-01-01')",
                [],
            )
            .unwrap();
        let s = |v: &[&str]| v.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let on = |db: &Database| {
            let mut t: Vec<_> =
                db.list_tags_for_collection(&c).unwrap().into_iter().map(|t| t.tag).collect();
            t.sort();
            t
        };

        // A picked tag deleted meanwhile fails the whole edit.
        let err = db.edit_collection_tags(&c, &s(&["new"]), &s(&["gone"]), &s(&["old"]), None);
        assert!(err.is_err());
        assert_eq!(on(&db), ["old"]);
        assert!(!db.tag_exists("new").unwrap(), "nothing was registered");

        db.edit_collection_tags(&c, &s(&["New"]), &s(&["needs review"]), &s(&["old"]), None)
            .unwrap();
        assert_eq!(on(&db), ["needs review", "new"]);
        assert!(db.tag_exists("old").unwrap(), "removing keeps the tag");
        // Typed names are still checked strictly.
        assert!(db.edit_collection_tags(&c, &s(&["bad name"]), &[], &[], None).is_err());

        // A created tag is registered whoever adds it.
        db.edit_collection_tags(
            &c,
            &s(&["auto"]),
            &[],
            &[],
            Some(crate::engine::tag::AUTO_TAG_AUTHOR),
        )
        .unwrap();
        assert!(db.tag_exists("auto").unwrap());
        db.edit_collection_tags(&c, &[], &[], &s(&["auto"]), None).unwrap();

        // Inside a caller's transaction, a failed edit still undoes itself.
        db.conn().execute_batch("BEGIN").unwrap();
        assert!(db.edit_collection_tags(&c, &s(&["inner"]), &s(&["gone"]), &[], None).is_err());
        db.conn().execute_batch("COMMIT").unwrap();
        assert_eq!(on(&db), ["needs review", "new"]);
        assert!(!db.tag_exists("inner").unwrap());
    }

    #[test]
    fn applying_registers_through_every_write_path() {
        let db = db();
        let c = collection(&db, "c");
        let b = bookmark(&db, "a.rs");
        db.insert_collection_tag(&CollectionTag {
            collection_id: c.clone(),
            tag: "Api".into(),
            added_at: "2026-01-01T00:00:00Z".into(),
            added_by: None,
        })
        .unwrap();
        db.insert_tag(&Tag {
            bookmark_id: b,
            tag: " DB".into(),
            added_at: "2026-01-01T00:00:00Z".into(),
            added_by: None,
        })
        .unwrap();
        // Auto-populated collection tags are derived, never registered.
        db.insert_collection_tag(&CollectionTag {
            collection_id: c,
            tag: "derived".into(),
            added_at: "2026-01-01T00:00:00Z".into(),
            added_by: Some(crate::engine::tag::AUTO_TAG_AUTHOR.into()),
        })
        .unwrap();
        assert_eq!(names(&db), ["api", "db"]);
    }

    #[test]
    fn delete_removes_the_tag_everywhere() {
        let db = db();
        let c = collection(&db, "c");
        let b = bookmark(&db, "a.rs");
        db.apply_collection_tag(&c, "auth", None).unwrap();
        db.insert_tag(&Tag {
            bookmark_id: b.clone(),
            tag: "auth".into(),
            added_at: "2026-01-01T00:00:00Z".into(),
            added_by: None,
        })
        .unwrap();
        assert!(db.delete_tag("Auth").unwrap());
        assert!(names(&db).is_empty());
        assert!(db.list_tags_for_collection(&c).unwrap().is_empty());
        assert!(db.list_tags_for_bookmark(&b).unwrap().is_empty());
        assert!(!db.delete_tag("auth").unwrap());
    }

    #[test]
    fn rename_moves_every_use_and_merges_into_an_existing_tag() {
        let db = db();
        let c1 = collection(&db, "c1");
        let c2 = collection(&db, "c2");
        let b = bookmark(&db, "a.rs");
        db.apply_collection_tag(&c1, "authn", None).unwrap();
        db.apply_collection_tag(&c2, "authn", None).unwrap();
        db.apply_collection_tag(&c2, "auth", None).unwrap();
        db.insert_tag(&Tag {
            bookmark_id: b.clone(),
            tag: "authn".into(),
            added_at: "2026-01-01T00:00:00Z".into(),
            added_by: None,
        })
        .unwrap();

        assert_eq!(db.rename_tag("AUTHN", "Auth").unwrap(), "auth");
        assert_eq!(names(&db), ["auth"]);
        // c2 had both: merged into one row.
        assert_eq!(usage(&db, "auth"), (2, 1));
        assert!(db.rename_tag("missing", "x").is_err());
        assert!(db.rename_tag("auth", "bad name").is_err());
    }

    #[test]
    fn rename_to_a_new_name_keeps_unused_tags() {
        let db = db();
        db.create_tag("draft", Some("user")).unwrap();
        db.rename_tag("draft", "wip").unwrap();
        let tags = db.list_tags_with_usage().unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "wip");
        assert_eq!(tags[0].created_by.as_deref(), Some("user"));
    }

    /// Upgrading a database to V30 folds stored tags to one case (merging
    /// collisions), drops pull's `imported:` provenance tags, and the registry
    /// installed on open then lists every tag in use. Opening again is a no-op.
    #[test]
    fn upgrade_normalizes_existing_tags_and_fills_the_registry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codemark.db");
        {
            let db = Database::open(&path).unwrap();
            let c = collection(&db, "c");
            let b = bookmark(&db, "a.rs");
            // Rewind to a pre-V30, pre-registry database holding raw tags.
            let conn = db.conn();
            Database::drop_tag_registry_on(conn).unwrap();
            conn.execute_batch(&format!(
                "INSERT INTO collection_tags (collection_id, tag, added_at) VALUES
                     ('{c}', 'Auth', '2026-01-01T00:00:00Z'),
                     ('{c}', 'auth', '2026-02-01T00:00:00Z'),
                     ('{c}', 'ÑANDÚ', '2026-01-01T00:00:00Z'),
                     ('{c}', ' ', '2026-01-01T00:00:00Z');
                 INSERT INTO bookmark_tags (bookmark_id, tag, added_at) VALUES
                     ('{b}', ' API ', '2026-01-01T00:00:00Z'),
                     ('{b}', '	', '2026-01-01T00:00:00Z'),
                     ('{b}', 'imported:http://x/tours/1', '2026-01-01T00:00:00Z');
                 PRAGMA user_version = 29;"
            ))
            .unwrap();
        }

        let db = Database::open(&path).unwrap();
        assert_eq!(names(&db), ["api", "auth", "ñandú"]);
        assert_eq!(usage(&db, "auth"), (1, 0));
        assert_eq!(usage(&db, "api"), (0, 1));
        // Blank tags (tab, non-breaking space) are dropped, not stored as "".
        let blank: i64 = db
            .conn()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM bookmark_tags WHERE tag = '')
                      + (SELECT COUNT(*) FROM collection_tags WHERE tag = '')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blank, 0);
        // Merging `Auth` (older) into `auth` keeps the first use, and the
        // registry dates the tag by it.
        let added_at: String = db
            .conn()
            .query_row("SELECT added_at FROM collection_tags WHERE tag = 'auth'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(added_at, "2026-01-01T00:00:00Z");
        let auth = db.list_tags_with_usage().unwrap().into_iter().find(|t| t.name == "auth");
        assert_eq!(auth.unwrap().created_at, "2026-01-01T00:00:00Z");
        let version = db.content_version().unwrap();
        drop(db);

        // Reopening finds the registry in place and writes nothing, so it
        // doesn't look like a change to a live TUI.
        let db = Database::open(&path).unwrap();
        assert_eq!(names(&db), ["api", "auth", "ñandú"]);
        assert_eq!(db.content_version().unwrap(), version);
    }
}
