use crate::engine::bookmark::{Collection, CollectionHealth};
use crate::error::Result;
use crate::storage::db::Database;

impl Database {
    pub fn insert_collection(&self, collection: &Collection) -> Result<()> {
        tracing::debug!(target: "codemark::db", id = %collection.id, name = %collection.name, "inserting collection");
        self.conn().execute(
            "INSERT INTO collections (id, name, description, visibility, created_at, created_by, created_branch, published_at, published_commit_sha, repo_url, repo_id, status, health, health_computed_at, updated_at, imported_from_url, prompt)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            rusqlite::params![
                collection.id,
                collection.name,
                collection.description,
                collection.visibility.to_string(),
                collection.created_at,
                collection.created_by,
                collection.created_branch,
                collection.published_at,
                collection.published_commit_sha,
                collection.repo_url,
                collection.repo_id,
                collection.status,
                collection.health.as_ref().map(|h| h.to_string()),
                collection.health_computed_at,
                collection.updated_at,
                collection.imported_from_url,
                collection.prompt,
            ],
        )?;
        Ok(())
    }

    /// Get a collection by its exact name.
    pub fn get_collection_by_name(&self, name: &str) -> Result<Option<Collection>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, name, description, visibility, created_at, created_by, created_branch, published_at, published_commit_sha, repo_url, repo_id, status, health, health_computed_at, updated_at, imported_from_url, prompt
             FROM collections WHERE name = ?1",
        )?;
        let mut rows = stmt.query_map([name], row_to_collection)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Get every collection previously imported from the given source URL,
    /// ordered oldest-first.
    ///
    /// Used to make `pull` idempotent: a collection imported from a remote tour
    /// records that tour's URL in `imported_from_url`, so re-pulling the same
    /// tour finds and removes the prior copies instead of duplicating them.
    ///
    /// Returns *all* matches (not just one) so a database that accumulated
    /// duplicates under the old pull behavior is fully repaired in a single
    /// re-pull rather than one copy at a time.
    pub fn get_collections_by_imported_url(&self, url: &str) -> Result<Vec<Collection>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, name, description, visibility, created_at, created_by, created_branch, published_at, published_commit_sha, repo_url, repo_id, status, health, health_computed_at, updated_at, imported_from_url, prompt
             FROM collections WHERE imported_from_url = ?1
             ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([url], row_to_collection)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Get a collection by its unique ID.
    pub fn get_collection_by_id(&self, id: &str) -> Result<Option<Collection>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, name, description, visibility, created_at, created_by, created_branch, published_at, published_commit_sha, repo_url, repo_id, status, health, health_computed_at, updated_at, imported_from_url, prompt
             FROM collections WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map([id], row_to_collection)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Get a collection by its ID prefix (at least 4 characters).
    pub fn get_collection_by_id_prefix(&self, prefix: &str) -> Result<Option<Collection>> {
        if prefix.len() < 4 {
            return Err(crate::error::Error::Input(
                "Collection ID prefix must be at least 4 characters".into(),
            ));
        }
        let mut stmt = self.conn().prepare(
            "SELECT id, name, description, visibility, created_at, created_by, created_branch, published_at, published_commit_sha, repo_url, repo_id, status, health, health_computed_at, updated_at, imported_from_url, prompt
             FROM collections WHERE id LIKE ?1",
        )?;
        let pattern = format!("{prefix}%");
        let results: Vec<Collection> =
            stmt.query_map([&pattern], row_to_collection)?.filter_map(|r| r.ok()).collect();

        match results.len() {
            0 => Ok(None),
            1 => Ok(Some(results.into_iter().next().unwrap())),
            _ => Err(crate::error::Error::Input(format!(
                "Ambiguous collection ID prefix '{prefix}': matches {} collections",
                results.len()
            ))),
        }
    }

    /// List all collections with their bookmark counts.
    pub fn list_collections(&self) -> Result<Vec<(Collection, usize)>> {
        let mut stmt = self.conn().prepare(
            "SELECT c.id, c.name, c.description, c.visibility, c.created_at, c.created_by, c.created_branch,
             c.published_at, c.published_commit_sha, c.repo_url, c.repo_id, c.status, c.health, c.health_computed_at, c.updated_at, c.imported_from_url, c.prompt,
             COUNT(cb.bookmark_id) AS bookmark_count
             FROM collections c
             LEFT JOIN collection_bookmarks cb ON c.id = cb.collection_id
             GROUP BY c.id
             ORDER BY c.name",
        )?;
        let rows = stmt.query_map([], |row| {
            let collection = Collection {
                id: row.get(0)?,
                name: row.get(1)?,
                description: row.get(2)?,
                visibility: row.get::<_, String>(3)?.parse().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                created_at: row.get(4)?,
                created_by: row.get(5)?,
                created_branch: row.get(6)?,
                published_at: row.get(7)?,
                published_commit_sha: row.get(8)?,
                repo_url: row.get(9)?,
                repo_id: row.get(10)?,
                status: row.get(11)?,
                health: row.get::<_, Option<String>>(12)?.and_then(|h| h.parse().ok()),
                health_computed_at: row.get(13)?,
                updated_at: row.get(14)?,
                imported_from_url: row.get(15)?,
                prompt: row.get(16)?,
            };
            let count: usize = row.get(17)?;
            Ok((collection, count))
        })?;

        let results: Vec<(Collection, usize)> = rows.filter_map(|r| r.ok()).collect();
        Ok(results)
    }

    /// Search collections by text, returning matches with their bookmark counts.
    ///
    /// `query` matches (case-insensitively) against the collection name,
    /// description, and any of its tags. `tag` additionally restricts results to
    /// collections carrying that exact tag. With no filters this behaves like
    /// [`list_collections`].
    pub fn search_collections(
        &self,
        query: Option<&str>,
        tag: Option<&str>,
    ) -> Result<Vec<(Collection, usize)>> {
        let mut sql = String::from(
            "SELECT c.id, c.name, c.description, c.visibility, c.created_at, c.created_by, c.created_branch,
             c.published_at, c.published_commit_sha, c.repo_url, c.repo_id, c.status, c.health, c.health_computed_at, c.updated_at, c.imported_from_url, c.prompt,
             COUNT(DISTINCT cb.bookmark_id) AS bookmark_count
             FROM collections c
             LEFT JOIN collection_bookmarks cb ON c.id = cb.collection_id
             LEFT JOIN collection_tags ct ON c.id = ct.collection_id",
        );

        let mut conditions = Vec::new();
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(q) = query {
            // Escape LIKE metacharacters so a query like `my_service` or `100%`
            // is matched literally instead of as a wildcard pattern. The matching
            // `ESCAPE '\'` clause below tells SQLite `\` is the escape character.
            let escaped = q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            let like = format!("%{escaped}%");
            conditions.push(
                "(c.name LIKE ? ESCAPE '\\' OR c.description LIKE ? ESCAPE '\\' OR ct.tag LIKE ? ESCAPE '\\')"
                    .to_string(),
            );
            params.push(Box::new(like.clone()));
            params.push(Box::new(like.clone()));
            params.push(Box::new(like));
        }
        if let Some(t) = tag {
            conditions.push(
                "c.id IN (SELECT collection_id FROM collection_tags WHERE tag = ?)".to_string(),
            );
            params.push(Box::new(crate::engine::tag::normalize_tag(t)));
        }

        if !conditions.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conditions.join(" AND "));
        }

        sql.push_str(" GROUP BY c.id ORDER BY c.name");

        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            params.iter().map(|p| p.as_ref()).collect();
        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt.query_map(param_refs.as_slice(), |row| {
            let collection = row_to_collection(row)?;
            let count: usize = row.get(17)?;
            Ok((collection, count))
        })?;

        let results: Vec<(Collection, usize)> = rows.filter_map(|r| r.ok()).collect();
        Ok(results)
    }

    /// Delete a collection by ID, returning the number of bookmarks that were in it.
    pub fn delete_collection_by_id(&self, id: &str) -> Result<usize> {
        let conn = self.conn();

        // Delete the collection and its semantic embedding atomically so a failure
        // can't leave an orphan row in collection_embeddings (the vec0 table has no
        // FK cascade). When already inside a transaction (e.g. `import_pack` wraps a
        // whole pull), reuse it rather than opening a nested one — SQLite can't
        // `BEGIN` within a `BEGIN`; the caller then owns the commit/rollback.
        let owns_txn = conn.is_autocommit();
        if owns_txn {
            conn.execute_batch("BEGIN")?;
        }

        let result = (|| -> Result<usize> {
            let count: usize = conn
                .query_row(
                    "SELECT COUNT(*) FROM collection_bookmarks WHERE collection_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap_or(0);

            conn.execute("DELETE FROM collections WHERE id = ?1", [id])?;
            conn.execute("DELETE FROM collection_embeddings WHERE collection_id = ?1", [id])?;
            Ok(count)
        })();

        if owns_txn {
            match &result {
                Ok(_) => conn.execute_batch("COMMIT")?,
                Err(_) => {
                    let _ = conn.execute_batch("ROLLBACK");
                }
            }
        }

        result
    }

    /// Delete a collection and the bookmarks that belong to it exclusively.
    ///
    /// Bookmarks that also live in another collection are left in place so that
    /// deleting one collection can't silently remove entries the user still
    /// references elsewhere. Returns the number of bookmarks actually deleted.
    pub fn delete_collection_recursive(&mut self, id: &str) -> Result<usize> {
        let conn = self.conn_mut();
        let tx = conn.transaction()?;

        // Delete bookmarks in this collection that aren't a member of any other
        // collection. The number of affected rows is the deleted-bookmark count.
        let deleted = tx.execute(
            "DELETE FROM bookmarks WHERE id IN (
                 SELECT bookmark_id FROM collection_bookmarks WHERE collection_id = ?1
             ) AND id NOT IN (
                 SELECT bookmark_id FROM collection_bookmarks WHERE collection_id != ?1
             )",
            [id],
        )?;

        // Delete the collection itself (association records are deleted via ON DELETE CASCADE)
        tx.execute("DELETE FROM collections WHERE id = ?1", [id])?;

        // Drop the collection's semantic embedding (vec0 has no FK cascade).
        tx.execute("DELETE FROM collection_embeddings WHERE collection_id = ?1", [id])?;

        tx.commit()?;
        Ok(deleted)
    }

    /// Count how many bookmarks would be deleted along with a collection: those
    /// that belong to it and to no other collection. Bookmarks shared with
    /// another collection are preserved, so they aren't counted here.
    pub fn count_exclusive_collection_bookmarks(&self, id: &str) -> Result<usize> {
        let count = self.conn().query_row(
            "SELECT COUNT(*) FROM collection_bookmarks WHERE collection_id = ?1
                 AND bookmark_id NOT IN (
                     SELECT bookmark_id FROM collection_bookmarks WHERE collection_id != ?1
                 )",
            [id],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Delete a collection by name, returning the number of bookmarks that were in it.
    #[allow(dead_code)]
    pub fn delete_collection(&self, name: &str) -> Result<usize> {
        if let Some(c) = self.get_collection_by_name(name)? {
            self.delete_collection_by_id(&c.id)
        } else {
            Ok(0)
        }
    }

    /// Add bookmarks to a collection, appending at the end (or at a specific position).
    /// Returns the number actually added (skips duplicates).
    pub fn add_to_collection(&self, collection_id: &str, bookmark_ids: &[String]) -> Result<usize> {
        self.add_to_collection_at(collection_id, bookmark_ids, None)
    }

    /// Add bookmarks at a specific position (0-indexed). Existing items at >= position are shifted.
    /// If `at` is None, appends at the end.
    pub fn add_to_collection_at(
        &self,
        collection_id: &str,
        bookmark_ids: &[String],
        at: Option<usize>,
    ) -> Result<usize> {
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();

        let insert_pos = if let Some(pos) = at {
            // Shift existing items to make room
            self.conn().execute(
                "UPDATE collection_bookmarks SET position = position + ?1
                 WHERE collection_id = ?2 AND position >= ?3",
                rusqlite::params![bookmark_ids.len() as i64, collection_id, pos as i64],
            )?;
            pos
        } else {
            // Append: get current max position + 1
            let max_pos: i64 = self
                .conn()
                .query_row(
                    "SELECT COALESCE(MAX(position), -1) FROM collection_bookmarks WHERE collection_id = ?1",
                    [collection_id],
                    |row| row.get(0),
                )
                .unwrap_or(-1);
            (max_pos + 1) as usize
        };

        let mut added = 0;
        for (i, bm_id) in bookmark_ids.iter().enumerate() {
            let result = self.conn().execute(
                "INSERT OR IGNORE INTO collection_bookmarks (collection_id, bookmark_id, added_at, position)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![collection_id, bm_id, now, (insert_pos + i) as i64],
            );
            // A duplicate is ignored (0 rows), so an error is a real failure.
            added += result?;
        }
        Ok(added)
    }

    /// The stored position of `bookmark_id` in the collection, if it is in it.
    /// Positions can have gaps (removals don't renumber), so this is not the
    /// bookmark's index among the collection's steps.
    pub fn collection_position(
        &self,
        collection_id: &str,
        bookmark_id: &str,
    ) -> Result<Option<usize>> {
        use rusqlite::OptionalExtension;
        let position: Option<i64> = self
            .conn()
            .query_row(
                "SELECT position FROM collection_bookmarks
                 WHERE collection_id = ?1 AND bookmark_id = ?2",
                rusqlite::params![collection_id, bookmark_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(position.map(|p| p.max(0) as usize))
    }

    /// Reorder bookmarks in a collection. The `ordered_ids` list defines the new order.
    /// Bookmarks not in the list keep their relative order after the listed ones.
    pub fn reorder_collection(&self, collection_id: &str, ordered_ids: &[String]) -> Result<()> {
        for (i, bm_id) in ordered_ids.iter().enumerate() {
            self.conn().execute(
                "UPDATE collection_bookmarks SET position = ?1
                 WHERE collection_id = ?2 AND bookmark_id = ?3",
                rusqlite::params![i as i64, collection_id, bm_id],
            )?;
        }
        Ok(())
    }

    /// Remove bookmarks from a collection. Returns the number actually removed.
    pub fn remove_from_collection(
        &self,
        collection_id: &str,
        bookmark_ids: &[String],
    ) -> Result<usize> {
        let mut removed = 0;
        for bm_id in bookmark_ids {
            let n = self.conn().execute(
                "DELETE FROM collection_bookmarks
                 WHERE collection_id = ?1 AND bookmark_id = ?2",
                rusqlite::params![collection_id, bm_id],
            )?;
            removed += n;
        }
        Ok(removed)
    }

    /// List all collections that contain a specific bookmark.
    pub fn list_collections_for_bookmark(&self, bookmark_id: &str) -> Result<Vec<Collection>> {
        let mut stmt = self.conn().prepare(
            "SELECT c.id, c.name, c.description, c.visibility, c.created_at, c.created_by, c.created_branch,
             c.published_at, c.published_commit_sha, c.repo_url, c.repo_id, c.status, c.health, c.health_computed_at, c.updated_at, c.imported_from_url, c.prompt
             FROM collections c
             JOIN collection_bookmarks cb ON c.id = cb.collection_id
             WHERE cb.bookmark_id = ?1
             ORDER BY c.name",
        )?;
        let rows = stmt.query_map([bookmark_id], row_to_collection)?;
        let results: Vec<Collection> = rows.filter_map(|r| r.ok()).collect();
        Ok(results)
    }

    /// Replace the recorded creation prompt for a collection.
    ///
    /// The prompt is the author's polished intent, kept so the collection can be
    /// recreated from scratch if its bookmarks drift beyond repair. Overwrites
    /// any previous value (unlike tags/links, there is only ever one prompt).
    pub fn update_collection_prompt(&self, id: &str, prompt: Option<&str>) -> Result<()> {
        tracing::debug!(target: "codemark::db", id = %id, "updating collection prompt");
        self.conn().execute(
            "UPDATE collections SET prompt = ?1 WHERE id = ?2",
            rusqlite::params![prompt, id],
        )?;
        Ok(())
    }

    pub fn update_collection_health(
        &self,
        id: &str,
        health: Option<CollectionHealth>,
    ) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339();
        self.conn().execute(
            "UPDATE collections SET health = ?1, health_computed_at = ?2 WHERE id = ?3",
            rusqlite::params![health.map(|h| h.to_string()), now, id],
        )?;
        Ok(())
    }

    /// Recompute the health of a collection based on its bookmarks' health.
    /// Rule: stale > drifted > active. Archived bookmarks are excluded.
    pub fn recompute_collection_health(&self, id: &str) -> Result<Option<CollectionHealth>> {
        let health_str: Option<String> = self.conn().query_row(
            "WITH bookmark_health AS (
              SELECT r.health
              FROM collection_bookmarks cb
              JOIN bookmarks b ON b.id = cb.bookmark_id
              JOIN resolutions r ON b.current_resolution_id = r.id
              WHERE cb.collection_id = ?1 AND r.health != 'archived'
            )
            SELECT 
                   CASE
                     WHEN COUNT(*) = 0 THEN NULL
                     WHEN MAX(CASE WHEN health = 'stale'   THEN 1 ELSE 0 END) = 1 THEN 'stale'
                     WHEN MAX(CASE WHEN health = 'drifted' THEN 1 ELSE 0 END) = 1 THEN 'drifted'
                     ELSE 'active'
                   END AS health
            FROM bookmark_health",
            [id],
            |row| row.get(0),
        )?;

        let health = health_str.and_then(|s| s.parse().ok());
        self.update_collection_health(id, health)?;
        Ok(health)
    }

    /// How many collections each bookmark belongs to, in a single query.
    ///
    /// Bookmarks in no collection (orphans) are absent from the map, so a
    /// missing key means a count of zero. Meant to be called once per list
    /// build rather than querying membership row by row.
    pub fn membership_counts(&self) -> Result<std::collections::HashMap<String, usize>> {
        let mut stmt = self.conn().prepare(
            "SELECT bookmark_id, COUNT(*) FROM collection_bookmarks GROUP BY bookmark_id",
        )?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize)))?;
        let counts = rows.collect::<std::result::Result<std::collections::HashMap<_, _>, _>>()?;
        tracing::debug!(target: "codemark::db", bookmarks = counts.len(), "loaded collection membership counts");
        Ok(counts)
    }

    /// List IDs of collections that contain a specific bookmark.
    pub fn list_collection_ids_for_bookmark(&self, bookmark_id: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT collection_id FROM collection_bookmarks WHERE bookmark_id = ?1")?;
        let rows = stmt.query_map([bookmark_id], |row| row.get(0))?;
        let results: Vec<String> = rows.filter_map(|r| r.ok()).collect();
        Ok(results)
    }

    /// List all unique branches used by collections.
    pub fn list_all_branches(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn().prepare(
            "SELECT DISTINCT created_branch FROM collections
             WHERE created_branch IS NOT NULL
             ORDER BY created_branch",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        let mut branches = Vec::new();
        for branch in rows {
            branches.push(branch?);
        }
        Ok(branches)
    }
}

fn row_to_collection(row: &rusqlite::Row) -> rusqlite::Result<Collection> {
    Ok(Collection {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        visibility: row.get::<_, String>(3)?.parse().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?,
        created_at: row.get(4)?,
        created_by: row.get(5)?,
        created_branch: row.get(6)?,
        published_at: row.get(7)?,
        published_commit_sha: row.get(8)?,
        repo_url: row.get(9)?,
        repo_id: row.get(10)?,
        status: row.get(11)?,
        health: row.get::<_, Option<String>>(12)?.and_then(|h| h.parse().ok()),
        health_computed_at: row.get(13)?,
        updated_at: row.get(14)?,
        imported_from_url: row.get(15)?,
        prompt: row.get(16)?,
    })
}

#[cfg(test)]
mod tests {
    use crate::engine::bookmark::{
        Bookmark, BookmarkHealth, Collection, CollectionHealth, CollectionTag,
    };
    use crate::storage::db::Database;

    fn test_bookmark(id: &str) -> Bookmark {
        // Use unique file_path and query to avoid UNIQUE constraint violations
        Bookmark {
            id: id.to_string(),
            query: format!("(function_declaration) @{} /* {} */", "target", id),
            language: "swift".to_string(),
            grammar_source: None,
            forked_from: None,
            branch: None,
            file_path: format!("src/main_{}.swift", id),
            content_hash: None,
            commit_hash: None,
            health: BookmarkHealth::Active,
            resolution_method: None,
            last_resolved_at: None,
            stale_since: None,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            created_by: None,
            current_resolution_id: None,
            repo_id: None,
            tags: Vec::new(),
            annotations: Vec::new(),
            comments: vec![],
        }
    }

    fn test_collection(name: &str) -> Collection {
        Collection {
            id: format!("col-{name}"),
            name: name.to_string(),
            description: Some(format!("Test collection {name}")),
            visibility: crate::engine::bookmark::Visibility::Private,
            created_at: "2026-04-01T00:00:00Z".to_string(),
            created_by: None,
            created_branch: Some("main".to_string()),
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
        }
    }

    // Initialize test environment
    fn init_test_env() {}

    #[test]
    fn create_and_get_collection() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        let col = test_collection("bugfix-auth");
        db.insert_collection(&col).unwrap();

        let fetched = db.get_collection_by_name("bugfix-auth").unwrap().unwrap();
        assert_eq!(fetched.name, "bugfix-auth");
        assert_eq!(fetched.description, Some("Test collection bugfix-auth".to_string()));
    }

    // @lat: [[tests#Collection Creation Prompt#Prompt Survives A Round Trip]]
    #[test]
    fn collection_prompt_round_trips_and_updates() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();

        let mut col = test_collection("auth-rewrite");
        col.prompt = Some("Map the login path from the HTTP handler to the DB.".to_string());
        db.insert_collection(&col).unwrap();

        // The prompt reads back through every lookup path, not just by name.
        let by_name = db.get_collection_by_name("auth-rewrite").unwrap().unwrap();
        assert_eq!(by_name.prompt, col.prompt);
        let by_id = db.get_collection_by_id(&col.id).unwrap().unwrap();
        assert_eq!(by_id.prompt, col.prompt);

        // The prompt is single-valued: updating replaces rather than appends.
        db.update_collection_prompt(&col.id, Some("Map the login path, including 2FA.")).unwrap();
        let updated = db.get_collection_by_id(&col.id).unwrap().unwrap();
        assert_eq!(updated.prompt.as_deref(), Some("Map the login path, including 2FA."));

        db.update_collection_prompt(&col.id, None).unwrap();
        assert_eq!(db.get_collection_by_id(&col.id).unwrap().unwrap().prompt, None);
    }

    // @lat: [[tests#Collection Creation Prompt#Clearing Is Distinct From A Blank Value]]
    #[test]
    fn clearing_the_prompt_differs_from_storing_a_blank_one() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();

        let mut col = test_collection("blank-vs-cleared");
        col.prompt = Some("Original intent.".to_string());
        db.insert_collection(&col).unwrap();

        // Clearing stores SQL NULL, which reads back as None — the state that
        // means "no prompt recorded".
        db.update_collection_prompt(&col.id, None).unwrap();
        assert_eq!(db.get_collection_by_id(&col.id).unwrap().unwrap().prompt, None);

        // A blank string is a *different*, non-null state. The CLI rejects it so
        // it can't be reached there, but the storage layer stays faithful: it
        // must not silently coerce "" into NULL, or callers lose the ability to
        // tell "cleared" from "stored something useless".
        db.update_collection_prompt(&col.id, Some("")).unwrap();
        assert_eq!(
            db.get_collection_by_id(&col.id).unwrap().unwrap().prompt.as_deref(),
            Some(""),
            "storage must not coerce an empty prompt into NULL"
        );
    }

    // @lat: [[tests#Collection Creation Prompt#Prompt Does Not Shift The Bookmark Count]]
    #[test]
    fn collection_prompt_does_not_shift_aggregate_bookmark_count() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        db.insert_bookmark(&test_bookmark("bm-9001")).unwrap();

        // `prompt` sits immediately before the aggregated count in both
        // list/search projections, so a stale column index would silently read
        // the prompt text as the count.
        let mut col = test_collection("counted");
        col.prompt = Some("Why this tour exists.".to_string());
        db.insert_collection(&col).unwrap();
        db.add_to_collection(&col.id, &["bm-9001".to_string()]).unwrap();

        let listed = db.list_collections().unwrap();
        let (listed_col, listed_count) =
            listed.iter().find(|(c, _)| c.id == col.id).expect("collection listed");
        assert_eq!(listed_col.prompt, col.prompt);
        assert_eq!(*listed_count, 1);

        let found = db.search_collections(Some("counted"), None).unwrap();
        let (found_col, found_count) =
            found.iter().find(|(c, _)| c.id == col.id).expect("collection found");
        assert_eq!(found_col.prompt, col.prompt);
        assert_eq!(*found_count, 1);
    }

    #[test]
    fn get_collections_by_imported_url_returns_all_ordered() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        let url = "http://example.com/tours/dup";

        // Simulate a database that accumulated two collections sharing the same
        // imported URL (possible under the old, non-idempotent pull behavior).
        let mut older = test_collection("older");
        older.imported_from_url = Some(url.to_string());
        older.created_at = "2026-01-01T00:00:00Z".to_string();

        let mut newer = test_collection("newer");
        newer.imported_from_url = Some(url.to_string());
        newer.created_at = "2026-02-01T00:00:00Z".to_string();

        // Insert newest-first to prove the result is ordered by created_at, not
        // by row/insertion order.
        db.insert_collection(&newer).unwrap();
        db.insert_collection(&older).unwrap();

        // Every match is returned (so re-pull can repair legacy duplicates in
        // one pass), oldest-first.
        let found = db.get_collections_by_imported_url(url).unwrap();
        let ids: Vec<&str> = found.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec![older.id.as_str(), newer.id.as_str()]);

        assert!(db.get_collections_by_imported_url("http://example.com/none").unwrap().is_empty());
    }

    #[test]
    fn add_bookmarks_to_collection() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        db.insert_bookmark(&test_bookmark("bm-0001")).unwrap();
        db.insert_bookmark(&test_bookmark("bm-0002")).unwrap();
        let col = test_collection("sprint-1");
        db.insert_collection(&col).unwrap();

        let added =
            db.add_to_collection("col-sprint-1", &["bm-0001".into(), "bm-0002".into()]).unwrap();
        assert_eq!(added, 2);

        // Duplicate add is silently skipped
        let added = db.add_to_collection("col-sprint-1", &["bm-0001".into()]).unwrap();
        assert_eq!(added, 0);
    }

    #[test]
    fn membership_counts_cover_orphans_single_and_multiple_collections() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        for id in ["bm-orphan", "bm-one", "bm-many"] {
            db.insert_bookmark(&test_bookmark(id)).unwrap();
        }
        // No collections at all: every bookmark is an orphan.
        assert!(db.membership_counts().unwrap().is_empty());

        for name in ["a", "b", "c"] {
            db.insert_collection(&test_collection(name)).unwrap();
        }
        db.add_to_collection("col-a", &["bm-one".into(), "bm-many".into()]).unwrap();
        db.add_to_collection("col-b", &["bm-many".into()]).unwrap();
        db.add_to_collection("col-c", &["bm-many".into()]).unwrap();

        let counts = db.membership_counts().unwrap();
        assert_eq!(counts.get("bm-orphan"), None, "orphans have no entry");
        assert_eq!(counts.get("bm-one"), Some(&1));
        assert_eq!(counts.get("bm-many"), Some(&3));
    }

    #[test]
    fn list_collections_with_counts() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        db.insert_bookmark(&test_bookmark("bm-0001")).unwrap();
        db.insert_collection(&test_collection("col-a")).unwrap();
        db.insert_collection(&test_collection("col-b")).unwrap();
        db.add_to_collection("col-col-a", &["bm-0001".into()]).unwrap();

        let collections = db.list_collections().unwrap();
        assert_eq!(collections.len(), 2);
        // col-a has 1 bookmark, col-b has 0
        let (col_a, count_a) = collections.iter().find(|(c, _)| c.name == "col-a").unwrap();
        assert_eq!(*count_a, 1);
        assert_eq!(col_a.name, "col-a");
        let (_, count_b) = collections.iter().find(|(c, _)| c.name == "col-b").unwrap();
        assert_eq!(*count_b, 0);
    }

    #[test]
    fn search_collections_matches_name_description_and_tag() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        db.insert_bookmark(&test_bookmark("bm-0001")).unwrap();
        db.insert_collection(&test_collection("auth-refactor")).unwrap();
        db.insert_collection(&test_collection("payments")).unwrap();
        db.add_to_collection("col-auth-refactor", &["bm-0001".into()]).unwrap();

        // Tag one collection so we can exercise the tag path too.
        db.insert_collection_tag(&CollectionTag {
            collection_id: "col-payments".to_string(),
            tag: "billing".to_string(),
            added_at: "2026-04-01T00:00:00Z".to_string(),
            added_by: None,
        })
        .unwrap();

        // Name match, with the bookmark count carried through.
        let by_name = db.search_collections(Some("auth"), None).unwrap();
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].0.name, "auth-refactor");
        assert_eq!(by_name[0].1, 1);

        // Description match ("Test collection payments" contains "payments").
        let by_desc = db.search_collections(Some("payments"), None).unwrap();
        assert_eq!(by_desc.len(), 1);
        assert_eq!(by_desc[0].0.name, "payments");

        // Query matches a tag value.
        let by_tag_query = db.search_collections(Some("billing"), None).unwrap();
        assert_eq!(by_tag_query.len(), 1);
        assert_eq!(by_tag_query[0].0.name, "payments");

        // Exact tag filter.
        let by_tag = db.search_collections(None, Some("billing")).unwrap();
        assert_eq!(by_tag.len(), 1);
        assert_eq!(by_tag[0].0.name, "payments");

        // No filters lists everything.
        let all = db.search_collections(None, None).unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn search_collections_treats_like_wildcards_literally() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        db.insert_collection(&test_collection("my_service")).unwrap();
        db.insert_collection(&test_collection("myXservice")).unwrap();
        db.insert_collection(&test_collection("100percent")).unwrap();

        // `_` is a LIKE wildcard; without escaping, "my_service" would also match
        // "myXservice". Escaping means the underscore is matched literally.
        let hits = db.search_collections(Some("my_service"), None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0.name, "my_service");

        // `%` must not become a match-anything wildcard: without escaping, "100%"
        // would match "100percent"; escaped, it only matches a literal "100%".
        let hits = db.search_collections(Some("100%"), None).unwrap();
        assert!(hits.is_empty(), "escaped % should not match 100percent");

        // Sanity: the plain substring "100" still matches "100percent".
        let hits = db.search_collections(Some("100"), None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0.name, "100percent");
    }

    #[test]
    fn deleting_collection_removes_its_embedding() {
        use crate::embeddings::vec_store::{EmbeddingTarget, VecStore, VecStoreEntry};

        init_test_env();
        let db = Database::open_in_memory().unwrap();
        let store = VecStore::for_target(384, Default::default(), EmbeddingTarget::Collection);

        // Seed a collection with a raw embedding, then delete it by id.
        db.insert_collection(&test_collection("temp")).unwrap();
        store
            .insert(db.conn(), &VecStoreEntry { id: "col-temp".into(), embedding: vec![0.0; 384] })
            .unwrap();
        assert_eq!(store.count(db.conn()).unwrap(), 1);

        db.delete_collection_by_id("col-temp").unwrap();
        assert_eq!(store.count(db.conn()).unwrap(), 0, "by_id delete must drop the embedding");

        // The recursive delete path must clean up the embedding too.
        let mut db = db;
        db.insert_collection(&test_collection("temp2")).unwrap();
        store
            .insert(db.conn(), &VecStoreEntry { id: "col-temp2".into(), embedding: vec![0.0; 384] })
            .unwrap();
        db.delete_collection_recursive("col-temp2").unwrap();
        assert_eq!(store.count(db.conn()).unwrap(), 0, "recursive delete must drop the embedding");
    }

    #[test]
    fn recursive_delete_skips_bookmarks_shared_with_other_collections() {
        init_test_env();
        let mut db = Database::open_in_memory().unwrap();
        db.insert_bookmark(&test_bookmark("bm-0001")).unwrap();
        db.insert_bookmark(&test_bookmark("bm-0002")).unwrap();
        db.insert_collection(&test_collection("temp")).unwrap();
        db.insert_collection(&test_collection("other")).unwrap();

        // bm-0001 lives only in "temp"; bm-0002 is shared with "other".
        db.add_to_collection("col-temp", &["bm-0001".into(), "bm-0002".into()]).unwrap();
        db.add_to_collection("col-other", &["bm-0002".into()]).unwrap();

        // Only the exclusive bookmark counts toward deletion.
        assert_eq!(db.count_exclusive_collection_bookmarks("col-temp").unwrap(), 1);

        let deleted = db.delete_collection_recursive("col-temp").unwrap();
        assert_eq!(deleted, 1, "only the exclusive bookmark should be deleted");

        // The exclusive bookmark is gone; the shared one survives in "other".
        assert!(db.get_bookmark("bm-0001").unwrap().is_none());
        assert!(db.get_bookmark("bm-0002").unwrap().is_some());
        assert!(db.get_collection_by_name("temp").unwrap().is_none());
    }

    #[test]
    fn delete_collection_preserves_bookmarks() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        db.insert_bookmark(&test_bookmark("bm-0001")).unwrap();
        db.insert_collection(&test_collection("temp")).unwrap();
        db.add_to_collection("col-temp", &["bm-0001".into()]).unwrap();

        let removed_count = db.delete_collection("temp").unwrap();
        assert_eq!(removed_count, 1);

        // Collection is gone
        assert!(db.get_collection_by_name("temp").unwrap().is_none());
        // Bookmark still exists
        assert!(db.get_bookmark("bm-0001").unwrap().is_some());
    }

    #[test]
    fn remove_from_collection() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        db.insert_bookmark(&test_bookmark("bm-0001")).unwrap();
        db.insert_collection(&test_collection("sprint-1")).unwrap();
        db.add_to_collection("col-sprint-1", &["bm-0001".into()]).unwrap();

        let removed = db.remove_from_collection("col-sprint-1", &["bm-0001".into()]).unwrap();
        assert_eq!(removed, 1);

        let collections = db.list_collections_for_bookmark("bm-0001").unwrap();
        assert!(collections.is_empty());
    }

    #[test]
    fn test_collection_health_aggregation() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        let col = test_collection("health-test");
        db.insert_collection(&col).unwrap();

        let mut bm1 = test_bookmark("bm1");
        bm1.health = BookmarkHealth::Active;
        db.insert_bookmark(&bm1).unwrap();

        let mut bm2 = test_bookmark("bm2");
        bm2.health = BookmarkHealth::Drifted;
        db.insert_bookmark(&bm2).unwrap();

        db.add_to_collection(&col.id, &["bm1".into(), "bm2".into()]).unwrap();

        // Initial recompute should be 'drifted' (bm2 is drifted)
        let health = db.recompute_collection_health(&col.id).unwrap();
        assert_eq!(health, Some(CollectionHealth::Drifted));

        // Add a stale bookmark
        let mut bm3 = test_bookmark("bm3");
        bm3.health = BookmarkHealth::Stale;
        db.insert_bookmark(&bm3).unwrap();
        db.add_to_collection(&col.id, &["bm3".into()]).unwrap();

        let health = db.recompute_collection_health(&col.id).unwrap();
        assert_eq!(health, Some(CollectionHealth::Stale));

        // Archive the stale one, health should return to drifted
        let archive_res = crate::engine::bookmark::Resolution {
            is_dirty: false,
            id: "archive-res".to_string(),
            bookmark_id: "bm3".to_string(),
            resolved_at: chrono::Utc::now().to_rfc3339(),
            health: BookmarkHealth::Archived,
            commit_hash: None,
            method: crate::engine::bookmark::ResolutionMethod::Exact,
            match_count: Some(1),
            file_path: None,
            byte_range: None,
            line_range: None,
            content_hash: None,
            headline: None,
            snapshot: None,
            breadcrumbs: None,
        };
        db.insert_resolution(&archive_res).unwrap();
        db.update_bookmark_resolution_id("bm3", "archive-res").unwrap();

        let health = db.recompute_collection_health(&col.id).unwrap();
        assert_eq!(health, Some(CollectionHealth::Drifted));
    }

    #[test]
    fn test_empty_collection_health() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        let col = test_collection("empty");
        db.insert_collection(&col).unwrap();

        let health = db.recompute_collection_health(&col.id).unwrap();
        assert_eq!(health, None);
    }

    /// V26 rebuilds `collection_links` to widen its CHECK constraint. Re-running
    /// it over a populated table must keep every row, accept the new
    /// `artifact` kind, and still reject kinds outside the allowlist.
    #[test]
    fn artifact_link_kind_survives_v26_rebuild() {
        use crate::engine::bookmark::{CollectionLink, CollectionLinkKind};

        let mut db = Database::open_in_memory().unwrap();
        let col = test_collection("artifacts");
        db.insert_collection(&col).unwrap();
        for (i, kind) in
            [CollectionLinkKind::Pr, CollectionLinkKind::Artifact].into_iter().enumerate()
        {
            db.insert_collection_link(&CollectionLink {
                id: format!("link-{i}"),
                collection_id: col.id.clone(),
                kind,
                label: format!("{kind}"),
                url: format!("https://example.com/{kind}"),
                sort_order: i as i32,
                added_at: "2026-11-08T00:00:00Z".to_string(),
                added_by: Some("claude".to_string()),
            })
            .unwrap();
        }

        // Step back to v25 so the rebuild runs again over existing rows.
        db.conn().execute_batch("PRAGMA user_version = 25").unwrap();
        Database::run_migrations_on(db.conn_mut()).unwrap();

        let kinds: Vec<_> =
            db.list_links_for_collection(&col.id).unwrap().into_iter().map(|l| l.kind).collect();
        assert_eq!(kinds, vec![CollectionLinkKind::Pr, CollectionLinkKind::Artifact]);

        let bogus = db.conn().execute(
            "INSERT INTO collection_links (id, collection_id, kind, label, url, added_at)
             VALUES ('bad', ?1, 'bogus', 'x', 'https://x', '2026-11-08T00:00:00Z')",
            [&col.id],
        );
        assert!(bogus.is_err(), "CHECK constraint must still reject unknown kinds");
    }

    #[test]
    fn collection_position_is_the_stored_one_despite_gaps() {
        let db = Database::open_in_memory().unwrap();
        let coll = test_collection("gaps");
        db.insert_collection(&coll).unwrap();
        let ids: Vec<String> = ["a", "b", "c"]
            .iter()
            .map(|n| db.insert_bookmark(&test_bookmark(n)).unwrap())
            .collect();
        db.add_to_collection(&coll.id, &ids).unwrap();
        db.remove_from_collection(&coll.id, &ids[..1]).unwrap();
        assert_eq!(db.collection_position(&coll.id, &ids[1]).unwrap(), Some(1));
        assert_eq!(db.collection_position(&coll.id, &ids[0]).unwrap(), None);
    }
}
