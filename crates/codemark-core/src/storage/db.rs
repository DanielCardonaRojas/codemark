//! Database connection and migrations.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::error::Result;

const MIGRATION_001: &str = include_str!("../../../../migrations/V1__initial.sql");
const MIGRATION_002: &str = include_str!("../../../../migrations/V2__add_fts.sql");
const MIGRATION_003: &str = include_str!("../../../../migrations/V3__collection_ordering.sql");
const MIGRATION_004: &str = include_str!("../../../../migrations/V4__add_line_range.sql");
const MIGRATION_005: &str = include_str!("../../../../migrations/V5__add_embeddings.sql");
const MIGRATION_006: &str = include_str!("../../../../migrations/V6__add_fts_path_tags.sql");
const MIGRATION_007: &str = include_str!("../../../../migrations/V7__append_only_metadata.sql");
const MIGRATION_008: &str =
    include_str!("../../../../migrations/V8__add_identity_and_repo_metadata.sql");
const MIGRATION_009: &str = include_str!("../../../../migrations/V9__add_collection_branch.sql");
const MIGRATION_010: &str =
    include_str!("../../../../migrations/V10__add_comments_and_visibility.sql");
const MIGRATION_011: &str = include_str!("../../../../migrations/V11__add_publish_metadata.sql");
const MIGRATION_012: &str =
    include_str!("../../../../migrations/V12__add_resolution_display_fields.sql");
const MIGRATION_013: &str = include_str!("../../../../migrations/V13__add_published_tours.sql");
const MIGRATION_014: &str = include_str!("../../../../migrations/V14__add_imported_from_url.sql");
const MIGRATION_015: &str = include_str!("../../../../migrations/V15__add_collection_tags.sql");
const MIGRATION_016: &str = include_str!("../../../../migrations/V16__add_collection_links.sql");
const MIGRATION_017: &str =
    include_str!("../../../../migrations/V17__rename_bookmark_status_to_health.sql");
const MIGRATION_018: &str = include_str!("../../../../migrations/V18__add_collection_health.sql");
const MIGRATION_019: &str =
    include_str!("../../../../migrations/V19__add_bookmark_breadcrumbs.sql");
const MIGRATION_020: &str =
    include_str!("../../../../migrations/V20__rename_preview_lines_to_snapshot.sql");
const MIGRATION_021: &str = include_str!("../../../../migrations/V21__add_repo_id.sql");
const MIGRATION_022: &str = include_str!("../../../../migrations/V22__add_unique_constraint.sql");
const MIGRATION_023: &str =
    include_str!("../../../../migrations/V23__add_is_dirty_to_resolutions.sql");
const MIGRATION_024: &str = include_str!("../../../../migrations/V24__add_collection_prompt.sql");
const MIGRATION_025: &str =
    include_str!("../../../../migrations/V25__add_bookmark_grammar_source.sql");
const MIGRATION_026: &str = include_str!("../../../../migrations/V26__add_artifact_link_kind.sql");
const MIGRATION_027: &str = include_str!("../../../../migrations/V27__add_bookmark_forks.sql");
const MIGRATION_028: &str = include_str!("../../../../migrations/V28__add_comment_anchor.sql");
const MIGRATION_029: &str = include_str!("../../../../migrations/V29__add_agent_bridge.sql");
const MIGRATION_030: &str = include_str!("../../../../migrations/V30__normalize_tags.sql");
const MIGRATION_031: &str =
    include_str!("../../../../migrations/V31__add_collection_link_kind.sql");

/// Whether `schema.table` has a column named `column`. Used to read packs and
/// databases written by older versions, which lack columns added since.
pub fn has_column(conn: &rusqlite::Connection, schema: &str, table: &str, column: &str) -> bool {
    match conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1, ?2) WHERE name = ?3",
        rusqlite::params![table, schema, column],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(n) => n > 0,
        Err(e) => {
            // Callers read a missing column as an older schema and fall back
            // (anchored comments import as whole-bookmark ones), so say why.
            tracing::warn!(target: "codemark::db", schema, table, column, error = %e, "column lookup failed");
            false
        }
    }
}

/// SQLite database wrapper with automatic migrations.
pub struct Database {
    conn: Connection,
    path: PathBuf,
}

/// Triggers that register a tag in the `tags` table whenever it is applied:
/// `(trigger name, join table)`. Auto-populated collection tags are skipped.
const TAG_REGISTRY_TRIGGERS: &[(&str, &str)] = &[
    ("tags_register_bookmark_tag", "bookmark_tags"),
    ("tags_register_collection_tag", "collection_tags"),
];

/// Tables whose writes bump `content_version`: everything a list, preview or
/// comment view shows. Bookkeeping tables (agent sessions/deliveries,
/// embeddings, schema metadata) are deliberately left out.
const CONTENT_TABLES: &[&str] = &[
    "bookmarks",
    "bookmark_annotations",
    "bookmark_comments",
    "bookmark_tags",
    "collections",
    "collection_bookmarks",
    "collection_links",
    "collection_tags",
    "resolutions",
    "tags",
    "repos",
    "published_tours",
];

impl Database {
    /// Current schema version supported by this crate.
    pub const CURRENT_VERSION: i64 = 31;

    /// Open the database at the given path, run migrations.
    /// Returns an error if the parent directory does not exist.
    pub fn open(path: &Path) -> Result<Self> {
        tracing::info!(target: "codemark::db", path = %path.display(), "opening database");
        crate::embeddings::VecStore::load_extension()?;
        let conn = Connection::open(path)?;
        let mut db = Database { conn, path: path.to_path_buf() };
        db.init()?;
        Ok(db)
    }

    /// Create and open the database at the given path, creating parent directories if needed.
    pub fn create(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            // Initialize global config file if it doesn't exist
            if let Err(e) = crate::config::Config::init_global_default() {
                eprintln!("codemark: warning: failed to initialize global config: {e}");
            }
        }
        Self::open(path)
    }

    /// Open an in-memory database (for testing).
    pub fn open_in_memory() -> Result<Self> {
        crate::embeddings::VecStore::load_extension()?;
        let conn = Connection::open_in_memory()?;
        let mut db = Database { conn, path: PathBuf::from(":memory:") };
        db.init()?;
        Ok(db)
    }

    /// Get a reference to the underlying connection.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Get a mutable reference to the underlying connection.
    /// Use with caution - only for operations that require mutability.
    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Get the path to this database.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `PRAGMA data_version`: changes whenever *another* connection (another
    /// process, e.g. the CLI) commits to this database, never for this
    /// connection's own writes. A cheap read with no disk I/O, so a
    /// long-lived reader can poll it to notice external writes.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self.conn.query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    fn init(&mut self) -> Result<()> {
        // Set busy timeout to 30 seconds to handle concurrent access
        self.conn.busy_timeout(std::time::Duration::from_secs(30))?;
        self.conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;",
        )?;
        self.run_migrations()?;
        // Local databases only: packs are migrated with `run_migrations_on`
        // and must stay free of triggers (see the pack schema allowlist).
        // The registry goes first so `content_version` also tracks `tags`.
        Self::ensure_tag_registry_on(&self.conn)?;
        Self::ensure_content_version_on(&self.conn)?;
        Ok(())
    }

    fn run_migrations(&mut self) -> Result<()> {
        Self::run_migrations_on(&mut self.conn)
    }

    pub fn run_migrations_on(conn: &mut Connection) -> Result<()> {
        let current_version = Self::get_schema_version(conn);

        let migrations = [
            (1, MIGRATION_001),
            (2, MIGRATION_002),
            (3, MIGRATION_003),
            (4, MIGRATION_004),
            (5, MIGRATION_005),
            (6, MIGRATION_006),
            (7, MIGRATION_007),
            (8, MIGRATION_008),
            (9, MIGRATION_009),
            (10, MIGRATION_010),
            (11, MIGRATION_011),
            (12, MIGRATION_012),
            (13, MIGRATION_013),
            (14, MIGRATION_014),
            (15, MIGRATION_015),
            (16, MIGRATION_016),
            (17, MIGRATION_017),
            (18, MIGRATION_018),
            (19, MIGRATION_019),
            (20, MIGRATION_020),
            (21, MIGRATION_021),
            (22, MIGRATION_022),
            (23, MIGRATION_023),
            (24, MIGRATION_024),
            (25, MIGRATION_025),
            (26, MIGRATION_026),
            (27, MIGRATION_027),
            (28, MIGRATION_028),
            (29, MIGRATION_029),
            (30, MIGRATION_030),
            (31, MIGRATION_031),
        ];

        for (version, sql) in migrations {
            if current_version < version {
                tracing::debug!(target: "codemark::db", version, "running migration");
                if version == 7 {
                    // Special case for migration 7 which has complex logic
                    Self::migrate_to_v7_on(conn)?;
                } else if version == 11 || version == 27 {
                    // Migrations that rebuild a table referenced by foreign keys
                    // (11; 27 rebuilds `bookmarks`) must run with foreign keys OFF,
                    // or dropping the old table would cascade-delete its dependents.
                    let original_state: i64 =
                        conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
                    conn.execute("PRAGMA foreign_keys = OFF", [])?;

                    let res = (|| -> Result<()> {
                        let tx = conn.transaction()?;
                        tx.execute_batch(sql)?;
                        Self::set_schema_version(&tx, version)?;
                        tx.commit()?;
                        Ok(())
                    })();

                    // Restore foreign keys state
                    let _ = conn.execute(
                        &format!(
                            "PRAGMA foreign_keys = {}",
                            if original_state != 0 { "ON" } else { "OFF" }
                        ),
                        [],
                    );
                    res?;
                } else if version == 30 {
                    // Tag normalization: the SQL drops junk rows, then case
                    // folding runs in Rust so it matches `normalize_tag`.
                    let tx = conn.transaction()?;
                    tx.execute_batch(sql)?;
                    Self::normalize_stored_tags_on(&tx)?;
                    Self::set_schema_version(&tx, version)?;
                    tx.commit()?;
                } else if version == 28 {
                    // Pure `ADD COLUMN` migrations, replayed idempotently: a
                    // database rewound to an older `user_version` (old packs,
                    // migration tests) may already hold these columns.
                    let tx = conn.transaction()?;
                    Self::add_columns_idempotent(&tx, sql)?;
                    Self::set_schema_version(&tx, version)?;
                    tx.commit()?;
                } else {
                    let tx = conn.transaction()?;
                    tx.execute_batch(sql)?;
                    Self::set_schema_version(&tx, version)?;
                    tx.commit()?;
                }

                // Post-migration hooks
                if version == 5 {
                    Self::init_embeddings_table_on(conn)?;
                }
            }
        }

        // Databases migrated by pre-release builds of the agent bridge (which
        // split V29 across V29-V32) may lack the columns V29 now creates.
        // Packs drop the agent tables entirely; nothing to repair there.
        if Self::get_schema_version(conn) >= 29 && has_column(conn, "main", "agent_sessions", "id")
        {
            for (column, ddl) in [
                ("push", "ALTER TABLE agent_sessions ADD COLUMN push INTEGER NOT NULL DEFAULT 1"),
                ("address", "ALTER TABLE agent_sessions ADD COLUMN address TEXT"),
            ] {
                if !has_column(conn, "main", "agent_sessions", column) {
                    tracing::debug!(target: "codemark::db", column, "adding agent_sessions column");
                    conn.execute_batch(ddl)?;
                }
            }
        }

        // Ensure embeddings tables exist if we're at or past version 5
        if Self::get_schema_version(conn) >= 5 {
            Self::ensure_embeddings_table_on(conn)?;
            Self::ensure_collection_embeddings_table_on(conn)?;
        }

        Ok(())
    }

    /// Install (or repair) the `content_version` counter: a one-row table that
    /// triggers bump on every insert/update/delete of the tables the TUI
    /// displays.
    ///
    /// `PRAGMA data_version` says *some* other connection committed, which
    /// includes bookkeeping no view shows (agent-session heartbeats, embedding
    /// writes). A long-lived reader checks this counter when `data_version`
    /// moves and reloads only if it moved too.
    ///
    /// This is an idempotent ensure step rather than a numbered migration on
    /// purpose: a migration that rebuilds a table drops that table's triggers,
    /// so they are re-checked on every open. When everything is in place it
    /// only reads `sqlite_master` and never writes, so opening a database
    /// doesn't itself look like a change to other connections.
    fn ensure_content_version_on(conn: &Connection) -> Result<()> {
        let mut stmt =
            conn.prepare("SELECT name FROM sqlite_master WHERE type IN ('table', 'trigger')")?;
        let present: std::collections::HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<_, _>>()?;

        let mut sql = String::new();
        if !present.contains("content_version") {
            sql.push_str(
                "CREATE TABLE IF NOT EXISTS content_version (
                     id INTEGER PRIMARY KEY CHECK (id = 1),
                     version INTEGER NOT NULL
                 );
                 INSERT OR IGNORE INTO content_version (id, version) VALUES (1, 0);\n",
            );
        }
        for table in CONTENT_TABLES.iter().filter(|t| present.contains(**t)) {
            for op in ["INSERT", "UPDATE", "DELETE"] {
                let name = format!("content_version_{table}_{}", op.to_lowercase());
                if !present.contains(&name) {
                    sql.push_str(&format!(
                        "CREATE TRIGGER IF NOT EXISTS {name} AFTER {op} ON {table} BEGIN
                             UPDATE content_version SET version = version + 1 WHERE id = 1;
                         END;\n"
                    ));
                }
            }
        }
        if !sql.is_empty() {
            tracing::debug!(target: "codemark::db", "installing content_version triggers");
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(&sql)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Rewrite every stored tag to its [`normalize_tag`] form, merging rows
    /// that collide once folded (`Auth` and `auth` on the same bookmark).
    ///
    /// [`normalize_tag`]: crate::engine::tag::normalize_tag
    fn normalize_stored_tags_on(conn: &Connection) -> Result<()> {
        let mut stmt =
            conn.prepare("SELECT tag FROM bookmark_tags UNION SELECT tag FROM collection_tags")?;
        let tags: Vec<String> =
            stmt.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
        for old in tags {
            let new = crate::engine::tag::normalize_tag(&old);
            if new.is_empty() {
                // Whitespace SQLite's trim() misses (tabs, non-breaking
                // spaces): there's no tag left, so drop the rows.
                tracing::debug!(target: "codemark::db", %old, "dropping blank stored tag");
                crate::storage::tag_repo::remove_tag_rows_on(conn, &old)?;
            } else if new != old {
                tracing::debug!(target: "codemark::db", %old, %new, "normalizing stored tag");
                crate::storage::tag_repo::retag_rows_on(conn, &old, &new)?;
            }
        }
        Ok(())
    }

    /// Install (or repair) the tag registry: the `tags` table, which lets a
    /// tag exist with nothing using it, and the triggers that register a tag
    /// whenever it is applied to a bookmark or collection. Because every write
    /// path goes through the join tables, the triggers keep the registry
    /// complete without each caller having to remember it.
    ///
    /// Local-only, like `content_version`, and for the same reason: packs are
    /// migrated in place *before* the pack schema check, which rejects any
    /// trigger or unknown table, so this can't be a numbered migration. The
    /// pack writer strips it with [`Self::drop_tag_registry_on`]. Read-only
    /// when everything is already in place.
    pub(crate) fn ensure_tag_registry_on(conn: &Connection) -> Result<()> {
        let mut stmt =
            conn.prepare("SELECT name FROM sqlite_master WHERE type IN ('table', 'trigger')")?;
        let present: std::collections::HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<_, _>>()?;

        let auto = crate::engine::tag::AUTO_TAG_AUTHOR;
        let mut sql = String::new();
        if !present.contains("tags") {
            sql.push_str(
                "CREATE TABLE IF NOT EXISTS tags (
                     name       TEXT PRIMARY KEY,
                     created_at TEXT NOT NULL,
                     created_by TEXT
                 );\n",
            );
            // Register every tag already in use, dated by its first use.
            let sources: Vec<String> = [
                ("bookmark_tags", "1"),
                ("collection_tags", &*format!("added_by IS NOT '{auto}'")),
            ]
            .iter()
            .filter(|(table, _)| present.contains(*table))
            .map(|(table, cond)| format!("SELECT tag, added_at FROM {table} WHERE {cond}"))
            .collect();
            if !sources.is_empty() {
                sql.push_str(&format!(
                    "INSERT OR IGNORE INTO tags (name, created_at)
                     SELECT tag, MIN(added_at) FROM ({}) GROUP BY tag;\n",
                    sources.join(" UNION ALL ")
                ));
            }
        }
        for (name, table) in TAG_REGISTRY_TRIGGERS {
            if present.contains(*table) && !present.contains(*name) {
                sql.push_str(&format!(
                    "CREATE TRIGGER IF NOT EXISTS {name} AFTER INSERT ON {table}
                     WHEN NEW.added_by IS NOT '{auto}'
                     BEGIN
                         INSERT OR IGNORE INTO tags (name, created_at, created_by)
                         VALUES (NEW.tag, NEW.added_at, NEW.added_by);
                     END;\n"
                ));
            }
        }
        if !sql.is_empty() {
            tracing::debug!(target: "codemark::db", "installing tag registry");
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(&sql)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Remove the tag registry (table and triggers). The pack writer calls
    /// this: a pack carries the tags applied to its contents, not the
    /// author's list of unused tags, and must contain no triggers.
    pub fn drop_tag_registry_on(conn: &Connection) -> Result<()> {
        let mut sql = String::new();
        for (name, _) in TAG_REGISTRY_TRIGGERS {
            sql.push_str(&format!("DROP TRIGGER IF EXISTS {name};\n"));
        }
        sql.push_str("DROP TABLE IF EXISTS tags;");
        conn.execute_batch(&sql)?;
        Ok(())
    }

    /// Remove the `content_version` table and its triggers. Packs carry only
    /// allowlisted tables and no triggers, so the pack writer strips this
    /// local-only change tracking before shipping.
    pub fn drop_content_version_on(conn: &Connection) -> Result<()> {
        let mut sql = String::new();
        for table in CONTENT_TABLES {
            for op in ["insert", "update", "delete"] {
                sql.push_str(&format!("DROP TRIGGER IF EXISTS content_version_{table}_{op};\n"));
            }
        }
        sql.push_str("DROP TABLE IF EXISTS content_version;");
        conn.execute_batch(&sql)?;
        Ok(())
    }

    /// The `content_version` counter: moves whenever a row the TUI displays
    /// (bookmarks, collections, notes, tags, comments, …) is written by any
    /// connection. See [`Self::ensure_content_version_on`].
    pub fn content_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT version FROM content_version WHERE id = 1", [], |r| r.get(0))?)
    }

    /// Run a migration made only of `ALTER TABLE ... ADD COLUMN` statements,
    /// skipping any column that already exists and any table that is absent.
    fn add_columns_idempotent(tx: &rusqlite::Transaction, sql: &str) -> Result<()> {
        let code: String = sql
            .lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        for statement in code.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            if let Err(e) = tx.execute_batch(statement) {
                // Packs may omit optional tables entirely (the registry treats
                // `bookmark_comments` as optional); nothing to extend there.
                let message = e.to_string();
                if message.contains("duplicate column name") || message.contains("no such table") {
                    tracing::debug!(target: "codemark::db", statement, %message, "column skipped");
                    continue;
                }
                return Err(e.into());
            }
        }
        Ok(())
    }

    /// Migrate to schema version 7: append-only metadata model
    /// This handles migrating existing data from the old schema to the new one.
    fn migrate_to_v7_on(conn: &mut Connection) -> Result<()> {
        let original_state: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        conn.execute("PRAGMA foreign_keys = OFF", [])?;

        let res = (|| -> Result<()> {
            // Run in a transaction for atomicity
            let tx = conn.transaction()?;

            // First run the base migration which creates new tables and recreates bookmarks
            tx.execute_batch(MIGRATION_007)?;

            // Now migrate existing data if we're coming from schema 6
            // Check if the old bookmarks table had data (we can tell by checking if annotations are empty)
            // Actually, the SQL migration should have already copied the bookmarks table data
            // We just need to migrate the annotations and tags

            // Try to migrate annotations from old schema
            // This will fail if the old columns don't exist (fresh install), so we ignore errors
            let migrate_annotations = |tx: &rusqlite::Transaction| -> Result<()> {
                tx.execute(
                    "INSERT INTO bookmark_annotations (id, bookmark_id, added_at, added_by, notes, context, source)
                     SELECT lower(hex(randomblob(16))), id, created_at, created_by, notes, context, 'migration'
                     FROM (SELECT id, created_at, created_by, notes, context FROM bookmarks WHERE notes IS NOT NULL OR context IS NOT NULL)
                     WHERE notes IS NOT NULL OR context IS NOT NULL",
                    [],
                )?;
                Ok(())
            };

            // Try to migrate tags from old schema
            let migrate_tags = |tx: &rusqlite::Transaction| -> Result<()> {
                tx.execute(
                    "INSERT INTO bookmark_tags (bookmark_id, tag, added_at, added_by)
                     SELECT bm.id, TRIM(json_each.value), bm.created_at, bm.created_by
                     FROM bookmarks bm, json_each(bm.tags)
                     WHERE json_valid(bm.tags) AND TRIM(json_each.value) != ''",
                    [],
                )?;
                Ok(())
            };

            // Only run legacy data migration when the old columns exist; surface other errors.
            let has_legacy_cols: bool = tx
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('bookmarks')
                     WHERE name IN ('notes','context','tags')",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map(|n| n >= 2)
                .unwrap_or(false);
            if has_legacy_cols {
                migrate_annotations(&tx)?;
                migrate_tags(&tx)?;
            }

            Self::set_schema_version(&tx, 7)?;

            tx.commit()?;
            Ok(())
        })();

        // Restore FK enforcement, preferring migration errors over restore errors.
        let restore_res = if original_state == 1 {
            conn.execute("PRAGMA foreign_keys = ON", []).map(|_| ())
        } else {
            Ok(())
        };
        // Migration error takes precedence over pragma-restore error.
        res.and_then(|_| restore_res.map_err(Into::into))
    }

    /// Initialize the sqlite-vec extension and create the embeddings table.
    /// This is called during migration 005.
    fn init_embeddings_table_on(conn: &mut Connection) -> Result<()> {
        use crate::embeddings::VecStore;

        // Create the vec0 virtual table with 384 dimensions (all-MiniLM-L6-v2)
        let store = VecStore::new(384);
        store.create_table(conn).map_err(|e| {
            crate::error::Error::Operation(format!("Failed to create embeddings table: {}", e))
        })?;

        Ok(())
    }

    /// Ensure the embeddings table exists, create it if it doesn't.
    /// This handles the case where the schema version is 5 but the table wasn't created.
    fn ensure_embeddings_table_on(conn: &mut Connection) -> Result<()> {
        use crate::embeddings::VecStore;

        // Check if table exists by trying to query it
        // vec0 virtual tables don't show up in sqlite_master like regular tables
        let exists = conn
            .query_row("SELECT COUNT(*) FROM bookmark_embeddings LIMIT 1", [], |row| {
                row.get::<_, i64>(0)
            })
            .is_ok();

        if !exists {
            // Create the vec0 virtual table with 384 dimensions (all-MiniLM-L6-v2)
            let store = VecStore::new(384);
            store.create_table(conn).map_err(|e| {
                crate::error::Error::Operation(format!("Failed to create embeddings table: {}", e))
            })?;
        }

        Ok(())
    }

    /// Ensure the collection embeddings table exists, creating it if it doesn't.
    ///
    /// Collections get their own vec0 table (parallel to `bookmark_embeddings`)
    /// so semantic search can rank collections independently of bookmarks.
    fn ensure_collection_embeddings_table_on(conn: &mut Connection) -> Result<()> {
        use crate::embeddings::VecStore;
        use crate::embeddings::vec_store::EmbeddingTarget;

        // vec0 virtual tables don't show up in sqlite_master, so probe with a query.
        let exists = conn
            .query_row("SELECT COUNT(*) FROM collection_embeddings LIMIT 1", [], |row| {
                row.get::<_, i64>(0)
            })
            .is_ok();

        if !exists {
            // Create the vec0 virtual table with 384 dimensions (all-MiniLM-L6-v2)
            let store = VecStore::for_target(384, Default::default(), EmbeddingTarget::Collection);
            store.create_table(conn).map_err(|e| {
                crate::error::Error::Operation(format!(
                    "Failed to create collection embeddings table: {}",
                    e
                ))
            })?;
        }

        Ok(())
    }

    fn schema_version(&self) -> i64 {
        Self::get_schema_version(&self.conn)
    }

    fn get_schema_version(conn: &Connection) -> i64 {
        // First try PRAGMA user_version as it's the standard way
        if let Ok(v @ 1..) = conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0)) {
            return v;
        }

        // Fallback to schema_meta table (internal bookkeeping)
        conn.query_row(
            "SELECT value FROM schema_meta WHERE key = 'schema_version'",
            [],
            |row: &rusqlite::Row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|v: String| v.parse().ok())
        .unwrap_or(0)
    }

    fn set_schema_version(conn: &Connection, version: i64) -> Result<()> {
        conn.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('schema_version', ?1)",
            [version.to_string()],
        )?;
        conn.execute(&format!("PRAGMA user_version = {version}"), [])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Initialize sqlite-vec extension for all tests
    // This must be called before any database operations
    fn init_test_env() {}

    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codemark.db");
        Database::open(&path).unwrap();
        (dir, path)
    }

    #[test]
    fn content_writes_bump_content_version_but_bookkeeping_does_not() {
        let (_dir, path) = temp_db();
        let db = Database::open(&path).unwrap();
        let start = db.content_version().unwrap();

        db.conn()
            .execute(
                "INSERT INTO collections (id, name, created_at) VALUES ('c1', 'c1', '2026-01-01')",
                [],
            )
            .unwrap();
        let after_insert = db.content_version().unwrap();
        assert!(after_insert > start);

        db.conn().execute("UPDATE collections SET name = 'renamed' WHERE id = 'c1'", []).unwrap();
        db.conn().execute("DELETE FROM collections WHERE id = 'c1'", []).unwrap();
        let after_delete = db.content_version().unwrap();
        assert_eq!(after_delete, after_insert + 2);

        // Schema bookkeeping isn't content.
        db.conn()
            .execute("UPDATE schema_meta SET value = value WHERE key = 'created_at'", [])
            .unwrap();
        assert_eq!(db.content_version().unwrap(), after_delete);
    }

    #[test]
    fn reopening_a_database_is_not_an_external_write() {
        let (_dir, path) = temp_db();
        let watcher = Database::open(&path).unwrap();
        let before = watcher.data_version().unwrap();

        drop(Database::open(&path).unwrap());

        assert_eq!(watcher.data_version().unwrap(), before);
    }

    #[test]
    fn a_dropped_content_trigger_is_reinstalled_on_open() {
        let (_dir, path) = temp_db();
        Database::open(&path)
            .unwrap()
            .conn()
            .execute_batch("DROP TRIGGER content_version_bookmarks_insert;")
            .unwrap();

        let db = Database::open(&path).unwrap();
        let exists: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'content_version_bookmarks_insert'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1);
    }

    #[test]
    fn open_in_memory_succeeds() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        let version = db.schema_version();
        assert_eq!(version, Database::CURRENT_VERSION);
    }

    #[test]
    fn migration_is_idempotent() {
        init_test_env();
        let mut db = Database::open_in_memory().unwrap();
        db.run_migrations().unwrap();
        assert_eq!(db.schema_version(), Database::CURRENT_VERSION);
    }

    #[test]
    fn tables_exist_after_migration() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        let tables: Vec<String> = db
            .conn()
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert!(tables.contains(&"bookmarks".to_string()));
        assert!(tables.contains(&"resolutions".to_string()));
        assert!(tables.contains(&"collections".to_string()));
        assert!(tables.contains(&"collection_bookmarks".to_string()));
        assert!(tables.contains(&"bookmark_comments".to_string()));
        assert!(tables.contains(&"published_tours".to_string()));
        assert!(tables.contains(&"schema_meta".to_string()));
    }

    #[test]
    fn foreign_keys_enabled() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        let fk: i64 = db.conn().query_row("PRAGMA foreign_keys", [], |row| row.get(0)).unwrap();
        assert_eq!(fk, 1);
    }

    #[test]
    fn has_column_detects_columns_per_schema() {
        init_test_env();
        let db = Database::open_in_memory().unwrap();
        assert!(has_column(db.conn(), "main", "bookmark_comments", "query"));
        assert!(!has_column(db.conn(), "main", "bookmark_comments", "no_such_column"));
        assert!(!has_column(db.conn(), "main", "no_such_table", "query"));

        // A V27-era table, as found in packs written before anchored comments.
        db.conn()
            .execute_batch(
                "ATTACH DATABASE ':memory:' AS pack;
                 CREATE TABLE pack.bookmark_comments (id TEXT, body TEXT);",
            )
            .unwrap();
        assert!(!has_column(db.conn(), "pack", "bookmark_comments", "query"));
        assert!(has_column(db.conn(), "pack", "bookmark_comments", "body"));
    }
}
