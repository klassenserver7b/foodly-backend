-- Canonical tag spellings (Foodly-FE #714): renaming a tag (its id is the name) carries its
-- recipe_tags rows along. The renaming itself is a one-off in Rust right after the migrations
-- (`canonicalize_tags` in src/db/mod.rs, claim `029_canonical_tags`), so it uses the same
-- `canonical_tag_name` as recipe saves instead of SQL `lower()`/`upper()`, which follow the
-- database's locale and may leave umlauts alone.

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'recipe_tags_tag_id_fkey' AND confupdtype = 'c'
    ) THEN
        ALTER TABLE recipe_tags DROP CONSTRAINT IF EXISTS recipe_tags_tag_id_fkey;
        ALTER TABLE recipe_tags ADD CONSTRAINT recipe_tags_tag_id_fkey
            FOREIGN KEY (tag_id) REFERENCES tags(id) ON DELETE CASCADE ON UPDATE CASCADE;
    END IF;
END
$$;
