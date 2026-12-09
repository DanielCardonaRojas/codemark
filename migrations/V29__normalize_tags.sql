-- V29__normalize_tags.sql
--
-- Tags become one case-insensitive namespace (see engine::tag::normalize_tag).
-- Data only, no schema: packs are migrated in place before the pack schema
-- check, so this migration must not add tables or triggers. The tag registry
-- (`tags` table + its triggers) is local-only and installed on open instead,
-- see Database::ensure_tag_registry_on.
--
-- Case folding itself runs in Rust right after this file
-- (Database::normalize_stored_tags_on) so it matches normalize_tag for
-- non-ASCII names, which SQLite's lower() leaves alone.

-- Pull used to tag every pulled bookmark `imported:<source url>`. Nothing reads
-- it (collections keep `imported_from_url`) and it would put one tag per
-- source into the tag list.
DELETE FROM bookmark_tags WHERE tag LIKE 'imported:%';

DELETE FROM bookmark_tags WHERE trim(tag) = '';
DELETE FROM collection_tags WHERE trim(tag) = '';
