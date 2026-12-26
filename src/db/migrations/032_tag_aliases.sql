-- Tag aliases (Foodly-FE #764, #695): a renamed tag keeps its old id as an alias, so tags and text tokens from old
-- clients, the offline queue and drafts are mapped to the new id on every save instead of bringing the old tag back.
-- `old_id_lower` is the old id's `tag_token_key` (normalized, lowercased in Rust, not by the database's locale).
-- Deleting a target is refused, so a merge or cleanup cannot drop the aliases silently (`merge_tags` moves them first).
-- The renames themselves are a one-off in Rust (`migrate_legacy_tags` in src/db/mod.rs, claim `032_tag_aliases`).

CREATE TABLE IF NOT EXISTS tag_aliases (
    old_id_lower TEXT PRIMARY KEY,
    new_id TEXT NOT NULL REFERENCES tags(id) ON DELETE RESTRICT ON UPDATE CASCADE
);

CREATE INDEX IF NOT EXISTS tag_aliases_new_id_idx ON tag_aliases (new_id);
