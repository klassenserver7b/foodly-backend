-- Categories per shopping list (Foodly-FE #856): the list's own order and, per ingredient, a category other than
-- the default one. Existing lists have neither and look as before.

-- NULL = catalog order, also when that order is chosen explicitly. Kept as written; reads drop unknown categories and
-- append missing ones, so a changed catalog list needs no data migration.
ALTER TABLE shopping_lists ADD COLUMN IF NOT EXISTS category_order TEXT[];

-- The category a list remembers for an ingredient, also while no item of it is on the list. Free text is keyed by
-- its lower-cased name; the backend does that in Rust, since SQL lower() follows the database's locale.
-- Not visible by itself, so without a version trigger: the items it applies to are updated along with it.
CREATE TABLE IF NOT EXISTS shopping_list_item_categories (
    id             BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    list_id        BIGINT NOT NULL REFERENCES shopping_lists(id) ON DELETE CASCADE,
    ingredient_id  BIGINT REFERENCES ingredients(id) ON DELETE CASCADE,
    name_key       TEXT,
    category       TEXT   NOT NULL,
    CONSTRAINT shopping_list_item_categories_key_check CHECK (num_nonnulls(ingredient_id, name_key) = 1),
    CONSTRAINT shopping_list_item_categories_unique UNIQUE NULLS NOT DISTINCT (list_id, ingredient_id, name_key)
);
CREATE INDEX IF NOT EXISTS idx_shopping_list_item_categories_ingredient
    ON shopping_list_item_categories (ingredient_id);

-- Same list as in 014 and 028, re-added on every start like there.
ALTER TABLE shopping_list_item_categories DROP CONSTRAINT IF EXISTS shopping_list_item_categories_category_check;
ALTER TABLE shopping_list_item_categories ADD CONSTRAINT shopping_list_item_categories_category_check CHECK (category IN (
    'gemuese', 'obst', 'kraeuter', 'gewuerze', 'getreide_mehl', 'nudeln_reis',
    'huelsenfruechte', 'nuesse_samen', 'milchprodukte_eier', 'fleisch', 'fisch',
    'oele_fette', 'backzutaten', 'brot_backwaren', 'zucker_suesses',
    'saucen_wuerzmittel', 'getraenke', 'sonstiges'
));

-- An ingredient's catalog category is its items' `defaultCategory`, so a change there is visible in the lists.
CREATE OR REPLACE FUNCTION ingredients_bump_shopping_lists() RETURNS trigger AS $$
BEGIN
    UPDATE shopping_lists SET version = version + 1, updated_at = now()
    WHERE id IN (SELECT list_id FROM shopping_list_items WHERE ingredient_id = NEW.id);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER ingredients_bump_shopping_lists
    AFTER UPDATE OF category ON ingredients
    FOR EACH ROW WHEN (OLD.category IS DISTINCT FROM NEW.category)
    EXECUTE FUNCTION ingredients_bump_shopping_lists();
