-- V31__add_collection_link_kind.sql
--
-- Adds the `collection` collection link kind: a link to another collection
-- in the same database (URL `codemark://collection/<id>`), the foundation for
-- linking related collections. SQLite cannot alter a CHECK constraint in
-- place, so the table is rebuilt. Nothing holds a foreign key into
-- collection_links, so the rebuild is safe with foreign_keys enabled.
--
-- Unlike V26 this never uses `ALTER TABLE ... RENAME`: a rename re-validates
-- every trigger in the schema, and a pack migrated from before V27 carries
-- V27's `bookmarks_ai/ad/au` triggers without the `bookmarks_fts` table they
-- write to (packs strip FTS), so the rename would fail. The rows are copied
-- aside and back instead; DROP and CREATE TABLE don't re-validate.
--
-- The rebuild drops the table's content_version triggers; the ensure step on
-- open reinstalls them.

CREATE TEMP TABLE collection_links_v31 AS
SELECT id, collection_id, kind, label, url, sort_order, added_at, added_by FROM collection_links;

DROP TABLE collection_links;

CREATE TABLE collection_links (
    id            TEXT PRIMARY KEY NOT NULL,       -- ULID or UUID
    collection_id TEXT NOT NULL,
    kind          TEXT NOT NULL,
    label         TEXT NOT NULL,
    url           TEXT NOT NULL,
    sort_order    INTEGER NOT NULL DEFAULT 0,
    added_at      TEXT NOT NULL,
    added_by      TEXT,
    FOREIGN KEY (collection_id) REFERENCES collections(id) ON DELETE CASCADE,
    CHECK (kind IN ('pr', 'issue', 'doc', 'discussion', 'dashboard', 'repo', 'tour', 'artifact', 'collection', 'other'))
);

INSERT INTO collection_links (id, collection_id, kind, label, url, sort_order, added_at, added_by)
SELECT id, collection_id, kind, label, url, sort_order, added_at, added_by FROM collection_links_v31;

DROP TABLE collection_links_v31;

CREATE INDEX idx_collection_links_collection ON collection_links(collection_id, sort_order);
