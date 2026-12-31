-- The free-text time and the stored nutrition values of a recipe are gone (Foodly-FE #968): times live in
-- work_minutes/overall_minutes, nutrition is computed from the ingredients. The text of a time is kept as the first
-- note; stored nutrition values are dropped on purpose. 009 (nutrition) was removed with this: it would re-add the
-- column on every start.
--
-- The columns themselves are the guard for the one-off part. sync_version moves through the row trigger of 025.
-- Recipes that got such a note also get a new updated_at: an edit begun before (open editor, offline queue) still
-- holds the old notes and would overwrite the text, so it has to run into 409 STALE_RECIPE. Tag tokens in the text are rewritten with the notes by the Rust steps after the SQL (030, 032).

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_attribute
        WHERE attrelid = 'recipes'::regclass AND attname = 'time_display' AND NOT attisdropped
    ) THEN
        UPDATE recipes
        SET notes = ARRAY['Zeit: ' || regexp_replace(time_display, '^\s+|\s+$', '', 'g')] || notes,
            updated_at = now()
        WHERE time_display ~ '\S';
        ALTER TABLE recipes DROP COLUMN time_display;
    END IF;
    IF EXISTS (
        SELECT 1 FROM pg_attribute
        WHERE attrelid = 'recipes'::regclass AND attname = 'nutrition' AND NOT attisdropped
    ) THEN
        ALTER TABLE recipes DROP COLUMN nutrition;
    END IF;
END
$$;
