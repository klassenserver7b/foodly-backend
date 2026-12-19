-- Ingredient catalog (Foodly-FE #530): plural, category, aliases, density,
-- piece and unit weights, nutrition per 100 g. Maintained by migrations only,
-- there are no write endpoints. NULL always means "unknown", never 0.

ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS name_plural TEXT;
-- Whether a weight/volume amount shows the plural ("250 g Champignons") or the
-- singular ("300 g Hähnchenbrust"). Only meaningful with a plural.
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS weight_plural BOOLEAN;
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS category TEXT NOT NULL DEFAULT 'sonstiges';
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS density_g_per_ml NUMERIC(5,3);
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS piece_weight_g NUMERIC(7,1);
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS kcal_100g NUMERIC(6,1);
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS fat_100g NUMERIC(5,1);
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS carbs_100g NUMERIC(5,1);
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS sugar_100g NUMERIC(5,1);
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS protein_100g NUMERIC(5,1);
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS fiber_100g NUMERIC(5,1);
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS salt_100g NUMERIC(5,2);
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS nutrition_source TEXT;
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS created_at TIMESTAMPTZ NOT NULL DEFAULT now();
ALTER TABLE ingredients ADD COLUMN IF NOT EXISTS updated_at TIMESTAMPTZ NOT NULL DEFAULT now();

-- Checks are dropped and re-added on every start so a changed list (e.g. a new
-- category) takes effect by editing this file.
ALTER TABLE ingredients DROP CONSTRAINT IF EXISTS ingredients_category_check;
ALTER TABLE ingredients ADD CONSTRAINT ingredients_category_check CHECK (category IN (
    'gemuese', 'obst', 'kraeuter', 'gewuerze', 'getreide_mehl', 'nudeln_reis',
    'huelsenfruechte', 'nuesse_samen', 'milchprodukte_eier', 'fleisch', 'fisch',
    'oele_fette', 'backzutaten', 'brot_backwaren', 'zucker_suesses',
    'saucen_wuerzmittel', 'getraenke', 'sonstiges'
));

ALTER TABLE ingredients DROP CONSTRAINT IF EXISTS ingredients_values_check;
ALTER TABLE ingredients ADD CONSTRAINT ingredients_values_check CHECK (
    btrim(name) <> ''
    AND (name_plural IS NULL OR btrim(name_plural) <> '')
    AND (name_plural IS NOT NULL OR weight_plural IS NULL)
    AND (density_g_per_ml IS NULL OR density_g_per_ml > 0)
    AND (piece_weight_g IS NULL OR piece_weight_g > 0)
    AND (kcal_100g IS NULL OR kcal_100g >= 0)
    AND (fat_100g IS NULL OR fat_100g >= 0)
    AND (carbs_100g IS NULL OR carbs_100g >= 0)
    AND (sugar_100g IS NULL OR sugar_100g >= 0)
    AND (protein_100g IS NULL OR protein_100g >= 0)
    AND (fiber_100g IS NULL OR fiber_100g >= 0)
    AND (salt_100g IS NULL OR salt_100g >= 0)
);

CREATE UNIQUE INDEX IF NOT EXISTS ingredients_name_lower_key ON ingredients (lower(name));

CREATE TABLE IF NOT EXISTS ingredient_aliases (
    id            BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    ingredient_id BIGINT NOT NULL REFERENCES ingredients(id) ON DELETE CASCADE,
    alias         TEXT NOT NULL CHECK (btrim(alias) <> '')
);
CREATE UNIQUE INDEX IF NOT EXISTS ingredient_aliases_alias_lower_key ON ingredient_aliases (lower(alias));
CREATE INDEX IF NOT EXISTS idx_ingredient_aliases_ingredient ON ingredient_aliases (ingredient_id);

-- Units are stored normalized like `normalizeUnit` in the FE (trim, lowercase,
-- one trailing dot removed), so "Stück." and "stück" are the same key.
CREATE TABLE IF NOT EXISTS ingredient_unit_weights (
    ingredient_id BIGINT NOT NULL REFERENCES ingredients(id) ON DELETE CASCADE,
    unit          TEXT NOT NULL CHECK (unit <> ''),
    grams         NUMERIC(7,1) NOT NULL CHECK (grams > 0),
    PRIMARY KEY (ingredient_id, unit)
);

CREATE OR REPLACE FUNCTION ingredient_unit_weights_normalize() RETURNS trigger AS $$
BEGIN
    NEW.unit := regexp_replace(lower(regexp_replace(NEW.unit, '^\s+|\s+$', '', 'g')), '\.$', '');
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER ingredient_unit_weights_normalize
    BEFORE INSERT OR UPDATE OF unit ON ingredient_unit_weights
    FOR EACH ROW EXECUTE FUNCTION ingredient_unit_weights_normalize();

-- An alias must not equal any ingredient name (case-insensitive), checked from
-- both sides. The advisory lock on the lowercased text serializes a concurrent
-- alias insert and name insert of the same word, which would otherwise both
-- pass their check.
CREATE OR REPLACE FUNCTION ingredients_reject_alias_as_name() RETURNS trigger AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(530, hashtext(lower(NEW.name)));
    IF EXISTS (SELECT 1 FROM ingredient_aliases WHERE lower(alias) = lower(NEW.name)) THEN
        RAISE EXCEPTION 'ingredient name "%" is already an alias', NEW.name
            USING ERRCODE = 'unique_violation';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION ingredient_aliases_reject_name_as_alias() RETURNS trigger AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(530, hashtext(lower(NEW.alias)));
    IF EXISTS (SELECT 1 FROM ingredients WHERE lower(name) = lower(NEW.alias)) THEN
        RAISE EXCEPTION 'alias "%" is already an ingredient name', NEW.alias
            USING ERRCODE = 'unique_violation';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER ingredients_alias_collision
    BEFORE INSERT OR UPDATE OF name ON ingredients
    FOR EACH ROW EXECUTE FUNCTION ingredients_reject_alias_as_name();

CREATE OR REPLACE TRIGGER ingredient_aliases_name_collision
    BEFORE INSERT OR UPDATE OF alias ON ingredient_aliases
    FOR EACH ROW EXECUTE FUNCTION ingredient_aliases_reject_name_as_alias();

CREATE OR REPLACE FUNCTION ingredients_touch_updated_at() RETURNS trigger AS $$
BEGIN
    NEW.updated_at := now();
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER ingredients_touch_updated_at
    BEFORE UPDATE ON ingredients
    FOR EACH ROW EXECUTE FUNCTION ingredients_touch_updated_at();
