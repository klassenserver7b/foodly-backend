-- Recipe version for the FE's delta sync (Foodly-FE #624). `sync_version` grows with every change a
-- user can see in `GET /recipes/{id}`: content, tags, images, ratings, shares, group shares, owner.
-- `updated_at` stays the content timestamp: the conflict check (`baseUpdatedAt`, #557) compares it,
-- so it must not move on ratings or shares. Existing recipes start at 1.
--
-- Triggers instead of bumps in the handlers, so no write path can forget one. Several bumps in one
-- transaction are harmless: clients only compare for equality. Per-user data that is not part of
-- the detail (notes, comments, categories, public links) bumps nothing; `myRole` and
-- `myAccessSince` are per user too and reach the client through `GET /recipes/sync-state`.
-- Whatever is added to the recipe detail later needs its table wired up here as well.

ALTER TABLE recipes ADD COLUMN IF NOT EXISTS sync_version BIGINT NOT NULL DEFAULT 1;

-- Any change of a recipe column bumps the version, unless the statement already moves it (the
-- child triggers below do exactly that), so a child change counts once per statement.
CREATE OR REPLACE FUNCTION recipes_bump_sync_version() RETURNS trigger AS $$
BEGIN
    IF NEW.sync_version = OLD.sync_version AND NEW IS DISTINCT FROM OLD THEN
        NEW.sync_version := OLD.sync_version + 1;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER recipes_bump_sync_version
    BEFORE UPDATE ON recipes
    FOR EACH ROW EXECUTE FUNCTION recipes_bump_sync_version();

-- Child tables: one bump per recipe and statement (statement triggers with transition tables), not
-- one per row, so replacing 40 ingredient lines does not rewrite the recipe row 40 times. A
-- transition table can only belong to a single-event trigger, hence three triggers per table.
-- Rows of a recipe deleted in the same statement (ON DELETE CASCADE) find no recipe: no-op.

-- Tables with a `recipe_id` column.
CREATE OR REPLACE FUNCTION recipe_children_bump_sync_version() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        UPDATE recipes SET sync_version = sync_version + 1
        WHERE id IN (SELECT recipe_id FROM new_rows);
    ELSIF TG_OP = 'DELETE' THEN
        UPDATE recipes SET sync_version = sync_version + 1
        WHERE id IN (SELECT recipe_id FROM old_rows);
    ELSE
        UPDATE recipes SET sync_version = sync_version + 1
        WHERE id IN (SELECT recipe_id FROM new_rows UNION SELECT recipe_id FROM old_rows);
    END IF;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

-- Tables below `sections` (`section_id`). A cascade from a deleted section finds no section any
-- more, but deleting the section has bumped the recipe already.
CREATE OR REPLACE FUNCTION section_children_bump_sync_version() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        UPDATE recipes SET sync_version = sync_version + 1
        WHERE id IN (SELECT s.recipe_id FROM sections s
                     WHERE s.id IN (SELECT section_id FROM new_rows));
    ELSIF TG_OP = 'DELETE' THEN
        UPDATE recipes SET sync_version = sync_version + 1
        WHERE id IN (SELECT s.recipe_id FROM sections s
                     WHERE s.id IN (SELECT section_id FROM old_rows));
    ELSE
        UPDATE recipes SET sync_version = sync_version + 1
        WHERE id IN (SELECT s.recipe_id FROM sections s
                     WHERE s.id IN (SELECT section_id FROM new_rows
                                    UNION SELECT section_id FROM old_rows));
    END IF;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DO $$
DECLARE
    t RECORD;
BEGIN
    FOR t IN SELECT * FROM (VALUES
        ('sections', 'recipe_children_bump_sync_version'),
        ('recipe_tags', 'recipe_children_bump_sync_version'),
        ('recipe_images', 'recipe_children_bump_sync_version'),
        ('recipe_editors', 'recipe_children_bump_sync_version'),
        ('recipe_viewers', 'recipe_children_bump_sync_version'),
        ('recipe_groups', 'recipe_children_bump_sync_version'),
        ('user_ratings', 'recipe_children_bump_sync_version'),
        ('steps', 'section_children_bump_sync_version'),
        ('recipe_ingredients', 'section_children_bump_sync_version')
    ) AS v(tbl, fn)
    LOOP
        EXECUTE format('CREATE OR REPLACE TRIGGER %I AFTER INSERT ON %I
                        REFERENCING NEW TABLE AS new_rows
                        FOR EACH STATEMENT EXECUTE FUNCTION %I()',
                       t.tbl || '_sync_version_ins', t.tbl, t.fn);
        EXECUTE format('CREATE OR REPLACE TRIGGER %I AFTER UPDATE ON %I
                        REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
                        FOR EACH STATEMENT EXECUTE FUNCTION %I()',
                       t.tbl || '_sync_version_upd', t.tbl, t.fn);
        EXECUTE format('CREATE OR REPLACE TRIGGER %I AFTER DELETE ON %I
                        REFERENCING OLD TABLE AS old_rows
                        FOR EACH STATEMENT EXECUTE FUNCTION %I()',
                       t.tbl || '_sync_version_del', t.tbl, t.fn);
    END LOOP;
END
$$;

-- Shared rows the detail shows by reference: the catalog name of a linked ingredient and the name
-- of an image. Only real changes count; the catalog migrations re-run on every start.
CREATE OR REPLACE FUNCTION ingredients_bump_sync_version() RETURNS trigger AS $$
BEGIN
    UPDATE recipes SET sync_version = sync_version + 1
    WHERE id IN (SELECT s.recipe_id FROM sections s
                 JOIN recipe_ingredients ri ON ri.section_id = s.id
                 WHERE ri.ingredient_id = NEW.id);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER ingredients_bump_sync_version
    AFTER UPDATE OF name ON ingredients
    FOR EACH ROW WHEN (NEW.name IS DISTINCT FROM OLD.name)
    EXECUTE FUNCTION ingredients_bump_sync_version();

CREATE OR REPLACE FUNCTION images_bump_sync_version() RETURNS trigger AS $$
BEGIN
    UPDATE recipes SET sync_version = sync_version + 1
    WHERE main_image_id = NEW.id
       OR id IN (SELECT recipe_id FROM recipe_images WHERE image_id = NEW.id);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER images_bump_sync_version
    AFTER UPDATE OF name, hash ON images
    FOR EACH ROW WHEN (NEW.name IS DISTINCT FROM OLD.name OR NEW.hash IS DISTINCT FROM OLD.hash)
    EXECUTE FUNCTION images_bump_sync_version();
