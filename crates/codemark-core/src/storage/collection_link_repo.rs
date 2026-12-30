//! Collection link database operations.

use crate::engine::bookmark::{Collection, CollectionLink};
use crate::error::{Error, Result};
use crate::storage::db::Database;
use std::str::FromStr;

impl Database {
    /// Insert a link for a collection.
    pub fn insert_collection_link(&self, link: &CollectionLink) -> Result<()> {
        self.conn().execute(
            "INSERT INTO collection_links (id, collection_id, kind, label, url, sort_order, added_at, added_by)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                link.id,
                link.collection_id,
                link.kind.to_string(),
                link.label,
                link.url,
                link.sort_order,
                link.added_at,
                link.added_by,
            ],
        )?;
        Ok(())
    }

    /// List all links for a specific collection.
    pub fn list_links_for_collection(&self, collection_id: &str) -> Result<Vec<CollectionLink>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, collection_id, kind, label, url, sort_order, added_at, added_by 
             FROM collection_links 
             WHERE collection_id = ?1 
             ORDER BY sort_order ASC, added_at ASC",
        )?;
        let rows = stmt.query_map([collection_id], |row| {
            let kind_str: String = row.get(2)?;
            Ok(CollectionLink {
                id: row.get(0)?,
                collection_id: row.get(1)?,
                kind: crate::engine::bookmark::CollectionLinkKind::from_str(&kind_str)
                    .unwrap_or(crate::engine::bookmark::CollectionLinkKind::Other),
                label: row.get(3)?,
                url: row.get(4)?,
                sort_order: row.get(5)?,
                added_at: row.get(6)?,
                added_by: row.get(7)?,
            })
        })?;
        let results: Vec<CollectionLink> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(results)
    }

    /// Link collection `from_id` to the related collection `target_id`,
    /// appending a [`CollectionLinkKind::Collection`] link after the existing
    /// ones. Both ids are full ids. Linking a collection to itself is an
    /// input error; linking to a collection that is already linked returns
    /// the existing link rather than adding a duplicate.
    ///
    /// [`CollectionLinkKind::Collection`]: crate::engine::bookmark::CollectionLinkKind::Collection
    pub fn link_collections(
        &self,
        from_id: &str,
        target_id: &str,
        added_by: Option<String>,
    ) -> Result<CollectionLink> {
        if from_id == target_id {
            return Err(Error::Input("a collection cannot link to itself".to_string()));
        }
        self.get_collection_by_id(from_id)?
            .ok_or_else(|| Error::Input(format!("collection '{from_id}' not found")))?;
        let target = self
            .get_collection_by_id(target_id)?
            .ok_or_else(|| Error::Input(format!("collection '{target_id}' not found")))?;

        // Compare resolved targets, so an existing link that routes by a
        // unique id prefix counts as already linking the target.
        if let Some((link, _)) = self
            .list_linked_collections(from_id)?
            .into_iter()
            .find(|(_, linked)| linked.as_ref().is_some_and(|c| c.id == target.id))
        {
            tracing::debug!(target: "codemark::db", from_id, target_id, "collections already linked");
            return Ok(link);
        }

        let mut link = CollectionLink::to_collection(from_id, &target, added_by);
        // Saturating: `--position` accepts `i32::MAX`. A tie still lists the
        // new link last, as ties order by `added_at`.
        link.sort_order = self
            .list_links_for_collection(from_id)?
            .iter()
            .map(|l| l.sort_order.saturating_add(1))
            .max()
            .unwrap_or(0);
        self.insert_collection_link(&link)?;
        tracing::debug!(target: "codemark::db", from_id, target_id, "linked collections");
        Ok(link)
    }

    /// The collection links of `collection_id` that route to another
    /// collection, in link order, each paired with the collection it resolves
    /// to. The target is `None` when the link no longer resolves (the target
    /// was deleted, or its id prefix is now ambiguous), so a caller can show
    /// the dangling link rather than silently dropping it.
    pub fn list_linked_collections(
        &self,
        collection_id: &str,
    ) -> Result<Vec<(CollectionLink, Option<Collection>)>> {
        self.list_links_for_collection(collection_id)?
            .into_iter()
            .filter_map(|link| {
                let target_id = link.linked_collection_id()?;
                let target = match self.get_collection_by_id_prefix(&target_id) {
                    Ok(target) => target,
                    // An ambiguous (or too short) prefix is a dangling link,
                    // not a failure.
                    Err(Error::Input(_)) => None,
                    Err(e) => return Some(Err(e)),
                };
                Some(Ok((link, target)))
            })
            .collect()
    }

    /// Delete a link from a collection.
    pub fn delete_collection_link(&self, id: &str, collection_id: &str) -> Result<bool> {
        let count = self.conn().execute(
            "DELETE FROM collection_links WHERE id = ?1 AND collection_id = ?2",
            [id, collection_id],
        )?;
        Ok(count > 0)
    }

    /// Reorder links in a collection.
    pub fn reorder_collection_links(
        &self,
        collection_id: &str,
        ordered_ids: &[String],
    ) -> Result<()> {
        let tx = self.conn().unchecked_transaction()?;
        for (i, id) in ordered_ids.iter().enumerate() {
            let affected = tx.execute(
                "UPDATE collection_links SET sort_order = ?1 WHERE id = ?2 AND collection_id = ?3",
                rusqlite::params![i as i32, id, collection_id],
            )?;
            if affected != 1 {
                return Err(crate::error::Error::Input(format!(
                    "link ID '{}' not found in collection '{}'",
                    id, collection_id
                )));
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::engine::bookmark::{Collection, CollectionLink, CollectionLinkKind, Visibility};
    use crate::error::Error;
    use crate::route::Route;
    use crate::storage::db::Database;

    /// Collections with UUID-shaped ids, so 8-character prefixes are unique
    /// the way they are in a real database.
    fn collection(id: &str, name: &str) -> Collection {
        Collection {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            visibility: Visibility::Private,
            created_at: "2026-12-28T00:00:00Z".to_string(),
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
        }
    }

    const AUTH: &str = "aaaa1111-0000-0000-0000-000000000001";
    const DB: &str = "bbbb2222-0000-0000-0000-000000000002";
    const UI: &str = "cccc3333-0000-0000-0000-000000000003";

    fn fixture() -> Database {
        let db = Database::open_in_memory().unwrap();
        for (id, name) in [(AUTH, "auth-flow"), (DB, "db-layer"), (UI, "ui-shell")] {
            db.insert_collection(&collection(id, name)).unwrap();
        }
        db
    }

    #[test]
    fn link_collections_stores_a_collection_route_by_full_id() {
        let db = fixture();
        let link = db.link_collections(AUTH, DB, Some("claude".into())).unwrap();

        assert_eq!(link.collection_id, AUTH);
        assert_eq!(link.kind, CollectionLinkKind::Collection);
        assert_eq!(link.label, "db-layer");
        assert_eq!(Route::parse(&link.url), Some(Route::Collection(DB.into())));
        assert_eq!(link.linked_collection_id().as_deref(), Some(DB));
        assert_eq!(db.list_links_for_collection(AUTH).unwrap(), vec![link]);
    }

    #[test]
    fn link_collections_appends_after_existing_links() {
        let db = fixture();
        db.insert_collection_link(&CollectionLink {
            id: "issue".into(),
            collection_id: AUTH.into(),
            kind: CollectionLinkKind::Issue,
            label: "#1".into(),
            url: "https://github.com/o/r/issues/1".into(),
            sort_order: 4,
            added_at: "2026-12-28T00:00:00Z".into(),
            added_by: None,
        })
        .unwrap();

        let link = db.link_collections(AUTH, DB, None).unwrap();
        assert_eq!(link.sort_order, 5);
        // A link at the largest position doesn't overflow the next one.
        db.conn()
            .execute(
                "UPDATE collection_links SET sort_order = ?1 WHERE id = ?2",
                (i32::MAX, &link.id),
            )
            .unwrap();
        let last = db.link_collections(AUTH, UI, None).unwrap();
        assert_eq!(last.sort_order, i32::MAX);
        let kinds: Vec<_> =
            db.list_links_for_collection(AUTH).unwrap().into_iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            vec![
                CollectionLinkKind::Issue,
                CollectionLinkKind::Collection,
                CollectionLinkKind::Collection
            ]
        );
    }

    #[test]
    fn linking_twice_returns_the_existing_link() {
        let db = fixture();
        let first = db.link_collections(AUTH, DB, None).unwrap();
        let second = db.link_collections(AUTH, DB, None).unwrap();
        assert_eq!(first, second);
        assert_eq!(db.list_links_for_collection(AUTH).unwrap().len(), 1);
    }

    #[test]
    fn an_existing_prefix_link_counts_as_already_linked() {
        let db = fixture();
        let by_prefix = CollectionLink {
            id: "by-prefix".into(),
            collection_id: AUTH.into(),
            kind: CollectionLinkKind::Tour,
            label: "db".into(),
            url: "codemark://collection/bbbb2222".into(),
            sort_order: 0,
            added_at: "2026-12-28T00:00:00Z".into(),
            added_by: None,
        };
        db.insert_collection_link(&by_prefix).unwrap();

        assert_eq!(db.link_collections(AUTH, DB, None).unwrap(), by_prefix);
        assert_eq!(db.list_links_for_collection(AUTH).unwrap().len(), 1);
    }

    #[test]
    fn link_collections_rejects_self_links_and_unknown_collections() {
        let db = fixture();
        for (from, to) in [(AUTH, AUTH), (AUTH, "nope"), ("nope", DB)] {
            assert!(
                matches!(db.link_collections(from, to, None), Err(Error::Input(_))),
                "{from} -> {to}"
            );
        }
        assert!(db.list_links_for_collection(AUTH).unwrap().is_empty());
    }

    #[test]
    fn list_linked_collections_resolves_targets_and_keeps_dangling_links() {
        let db = fixture();
        db.link_collections(AUTH, DB, None).unwrap();
        db.link_collections(AUTH, UI, None).unwrap();
        // A hand-added link of another kind that routes by prefix still counts;
        // an ordinary web link does not.
        db.insert_collection_link(&CollectionLink {
            id: "by-prefix".into(),
            collection_id: AUTH.into(),
            kind: CollectionLinkKind::Tour,
            label: "db again".into(),
            url: "codemark://collection/bbbb2222".into(),
            sort_order: 10,
            added_at: "2026-12-28T00:00:00Z".into(),
            added_by: None,
        })
        .unwrap();
        db.insert_collection_link(&CollectionLink {
            id: "web".into(),
            collection_id: AUTH.into(),
            kind: CollectionLinkKind::Doc,
            label: "docs".into(),
            url: "https://example.com".into(),
            sort_order: 11,
            added_at: "2026-12-28T00:00:00Z".into(),
            added_by: None,
        })
        .unwrap();
        db.delete_collection_by_id(UI).unwrap();

        let linked: Vec<_> = db
            .list_linked_collections(AUTH)
            .unwrap()
            .into_iter()
            .map(|(link, target)| (link.label, target.map(|c| c.name)))
            .collect();
        assert_eq!(
            linked,
            vec![
                ("db-layer".to_string(), Some("db-layer".to_string())),
                ("ui-shell".to_string(), None),
                ("db again".to_string(), Some("db-layer".to_string())),
            ]
        );
    }

    /// V31 rebuilds `collection_links` to accept the `collection` kind.
    /// Replaying it over a populated table keeps every row.
    #[test]
    fn collection_link_kind_survives_v31_rebuild() {
        let mut db = fixture();
        db.link_collections(AUTH, DB, None).unwrap();

        db.conn().execute_batch("PRAGMA user_version = 30").unwrap();
        Database::run_migrations_on(db.conn_mut()).unwrap();

        let linked = db.list_linked_collections(AUTH).unwrap();
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].1.as_ref().map(|c| c.id.as_str()), Some(DB));

        let bogus = db.conn().execute(
            "INSERT INTO collection_links (id, collection_id, kind, label, url, added_at)
             VALUES ('bad', ?1, 'bogus', 'x', 'https://x', '2026-12-28T00:00:00Z')",
            [AUTH],
        );
        assert!(bogus.is_err(), "CHECK constraint must still reject unknown kinds");
    }
}
