-- Spelling of a linked ingredient line as entered (Foodly-FE #607): "Mehl" for the catalog entry
-- "Weizenmehl Type 405". Only ever a catalog alias of the linked entry, in the catalog's spelling;
-- NULL = show the catalog name (with the FE's plural rule). Existing rows stay NULL.

ALTER TABLE recipe_ingredients ADD COLUMN IF NOT EXISTS display_name TEXT;

-- Added once, not dropped and re-added on every start like 014's catalog checks: that would scan
-- all recipe lines under an exclusive lock at each start. Changing the rule needs a new migration.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'recipe_ingredients_display_name_check'
                     AND conrelid = 'recipe_ingredients'::regclass) THEN
        ALTER TABLE recipe_ingredients ADD CONSTRAINT recipe_ingredients_display_name_check
            CHECK (display_name IS NULL OR ingredient_id IS NOT NULL);
    END IF;
END
$$;

-- The alias trigger below and ON DELETE SET NULL of a catalog entry look lines up by ingredient.
CREATE INDEX IF NOT EXISTS idx_recipe_ingredients_ingredient ON recipe_ingredients (ingredient_id);

-- A spelling belongs to the entry it was chosen for: when the link changes or goes away (ON DELETE
-- SET NULL of the catalog entry also runs as an UPDATE of ingredient_id), the spelling goes too.
-- This also overrides a display_name set in the same UPDATE: a later migration that moves lines to
-- another entry must set the new spelling in a second statement.
CREATE OR REPLACE FUNCTION recipe_ingredients_clear_display_name() RETURNS trigger AS $$
BEGIN
    IF NEW.ingredient_id IS DISTINCT FROM OLD.ingredient_id THEN
        NEW.display_name := NULL;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER recipe_ingredients_clear_display_name
    BEFORE UPDATE OF ingredient_id ON recipe_ingredients
    FOR EACH ROW EXECUTE FUNCTION recipe_ingredients_clear_display_name();

-- A spelling is only valid while it is an alias of the entry. If a migration removes, renames or
-- moves that alias, the lines fall back to the catalog name; otherwise re-saving such a recipe
-- would send back a displayName the API now rejects. A change of case only takes the new spelling.
CREATE OR REPLACE FUNCTION ingredient_aliases_clear_display_names() RETURNS trigger AS $$
DECLARE
    kept TEXT;
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.ingredient_id = OLD.ingredient_id
       AND lower(NEW.alias) = lower(OLD.alias) THEN
        kept := NEW.alias;
    END IF;
    UPDATE recipe_ingredients
    SET display_name = kept
    WHERE ingredient_id = OLD.ingredient_id AND lower(display_name) = lower(OLD.alias);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER ingredient_aliases_clear_display_names
    AFTER DELETE OR UPDATE OF alias, ingredient_id ON ingredient_aliases
    FOR EACH ROW EXECUTE FUNCTION ingredient_aliases_clear_display_names();
