-- Shopping lists (Foodly-FE #659): personal or per group, items with their source recipes.
-- `version` grows with every change a reader of `GET /shopping-lists/{id}` could see; it is the list's
-- ETag, polled every few seconds. Triggers keep it current, so cascades from outside (a recipe or
-- ingredient deleted, a recipe renamed) count too. Several bumps per request are harmless: clients
-- only compare for equality. What a reader may see of a source recipe (its name) also depends on
-- their access, which does not bump the version; the name catches up with the next change.

CREATE TABLE IF NOT EXISTS shopping_lists (
    id          BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id     BIGINT REFERENCES users(id) ON DELETE CASCADE,
    group_id    BIGINT REFERENCES groups(id) ON DELETE CASCADE,
    name        TEXT        NOT NULL,
    version     BIGINT      NOT NULL DEFAULT 1,
    created_by  BIGINT REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT shopping_lists_owner_check CHECK (num_nonnulls(user_id, group_id) = 1),
    CONSTRAINT shopping_lists_name_check
        CHECK (name = btrim(name) AND char_length(name) BETWEEN 1 AND 60)
);
CREATE INDEX IF NOT EXISTS idx_shopping_lists_user ON shopping_lists (user_id) WHERE user_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_shopping_lists_group ON shopping_lists (group_id) WHERE group_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS shopping_list_items (
    id             BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    list_id        BIGINT      NOT NULL REFERENCES shopping_lists(id) ON DELETE CASCADE,
    position       INT         NOT NULL,
    name           TEXT        NOT NULL CHECK (char_length(name) BETWEEN 1 AND 200),
    ingredient_id  BIGINT REFERENCES ingredients(id) ON DELETE SET NULL,
    category       TEXT        NOT NULL DEFAULT 'sonstiges',
    amount         NUMERIC(12,3) CHECK (amount > 0),
    unit           TEXT,
    note           TEXT,
    checked        BOOLEAN     NOT NULL DEFAULT false,
    checked_by     BIGINT REFERENCES users(id) ON DELETE SET NULL,
    checked_at     TIMESTAMPTZ,
    created_by     BIGINT REFERENCES users(id) ON DELETE SET NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_shopping_list_items_list ON shopping_list_items (list_id, position);
CREATE INDEX IF NOT EXISTS idx_shopping_list_items_ingredient ON shopping_list_items (ingredient_id);

-- Same list as `ingredients_category_check` (014), keep both in step. Dropped and re-added on every
-- start like 014, so a new category only needs both files edited.
ALTER TABLE shopping_list_items DROP CONSTRAINT IF EXISTS shopping_list_items_category_check;
ALTER TABLE shopping_list_items ADD CONSTRAINT shopping_list_items_category_check CHECK (category IN (
    'gemuese', 'obst', 'kraeuter', 'gewuerze', 'getreide_mehl', 'nudeln_reis',
    'huelsenfruechte', 'nuesse_samen', 'milchprodukte_eier', 'fleisch', 'fisch',
    'oele_fette', 'backzutaten', 'brot_backwaren', 'zucker_suesses',
    'saucen_wuerzmittel', 'getraenke', 'sonstiges'
));

-- Which recipes (and plan entries) an item was added for: "für A, B". A deleted recipe takes its
-- source rows with it, the item stays; a deleted plan entry only clears the reference. NULLs stay
-- distinct in the unique key on purpose: clearing the entry may leave two equal rows (item, recipe,
-- NULL), which must not make deleting a plan entry fail; reads collapse them, inserts check first.
CREATE TABLE IF NOT EXISTS shopping_list_item_sources (
    item_id             BIGINT NOT NULL REFERENCES shopping_list_items(id) ON DELETE CASCADE,
    recipe_id           BIGINT NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    meal_plan_entry_id  BIGINT REFERENCES meal_plan_entries(id) ON DELETE SET NULL,
    CONSTRAINT shopping_list_item_sources_unique UNIQUE (item_id, recipe_id, meal_plan_entry_id)
);
CREATE INDEX IF NOT EXISTS idx_shopping_list_item_sources_recipe
    ON shopping_list_item_sources (recipe_id);
CREATE INDEX IF NOT EXISTS idx_shopping_list_item_sources_entry
    ON shopping_list_item_sources (meal_plan_entry_id);

-- A change of the list row itself (its name) bumps it, unless the statement already moves it.
CREATE OR REPLACE FUNCTION shopping_lists_bump_version() RETURNS trigger AS $$
BEGIN
    IF NEW.version = OLD.version AND NEW IS DISTINCT FROM OLD THEN
        NEW.version := OLD.version + 1;
        NEW.updated_at := now();
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER shopping_lists_bump_version
    BEFORE UPDATE ON shopping_lists
    FOR EACH ROW EXECUTE FUNCTION shopping_lists_bump_version();

-- Items: one bump per list and statement (transition tables need one trigger per event).
CREATE OR REPLACE FUNCTION shopping_list_items_bump_version() RETURNS trigger AS $$
BEGIN
    UPDATE shopping_lists SET version = version + 1, updated_at = now()
    WHERE id IN (
        SELECT list_id FROM changed_rows
    );
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

-- Sources: the list of their item. Rows cascading from a deleted item find no item: no-op, the
-- item's own trigger has bumped the list.
CREATE OR REPLACE FUNCTION shopping_list_item_sources_bump_version() RETURNS trigger AS $$
BEGIN
    UPDATE shopping_lists SET version = version + 1, updated_at = now()
    WHERE id IN (
        SELECT i.list_id FROM shopping_list_items i
        WHERE i.id IN (SELECT item_id FROM changed_rows)
    );
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DO $$
DECLARE
    t RECORD;
BEGIN
    FOR t IN SELECT * FROM (VALUES
        ('shopping_list_items', 'shopping_list_items_bump_version', 'INSERT', 'NEW'),
        ('shopping_list_items', 'shopping_list_items_bump_version', 'UPDATE', 'NEW'),
        ('shopping_list_items', 'shopping_list_items_bump_version', 'DELETE', 'OLD'),
        ('shopping_list_item_sources', 'shopping_list_item_sources_bump_version', 'INSERT', 'NEW'),
        ('shopping_list_item_sources', 'shopping_list_item_sources_bump_version', 'UPDATE', 'NEW'),
        ('shopping_list_item_sources', 'shopping_list_item_sources_bump_version', 'DELETE', 'OLD')
    ) AS v(tbl, fn, event, side)
    LOOP
        EXECUTE format(
            'CREATE OR REPLACE TRIGGER %I AFTER %s ON %I REFERENCING %s TABLE AS changed_rows '
            'FOR EACH STATEMENT EXECUTE FUNCTION %I()',
            t.tbl || '_bump_version_' || lower(t.event), t.event, t.tbl, t.side, t.fn
        );
    END LOOP;
END $$;

-- A renamed recipe changes the source names lists show.
CREATE OR REPLACE FUNCTION recipes_bump_shopping_lists() RETURNS trigger AS $$
BEGIN
    UPDATE shopping_lists SET version = version + 1, updated_at = now()
    WHERE id IN (
        SELECT i.list_id FROM shopping_list_item_sources s
        JOIN shopping_list_items i ON i.id = s.item_id
        WHERE s.recipe_id = NEW.id
    );
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER recipes_bump_shopping_lists
    AFTER UPDATE OF name ON recipes
    FOR EACH ROW WHEN (OLD.name IS DISTINCT FROM NEW.name)
    EXECUTE FUNCTION recipes_bump_shopping_lists();
