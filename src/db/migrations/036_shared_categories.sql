-- Shared categories in the access model (Foodly-FE #870). A category can be shared with people and groups; its recipes
-- are then visible to all of them, at most in the role the person who added the recipe has on it themselves.
-- No route writes the share tables yet (Foodly-FE #871).

CREATE TABLE IF NOT EXISTS user_category_members (
    category_id BIGINT      NOT NULL REFERENCES user_categories(id) ON DELETE CASCADE,
    user_id     BIGINT      NOT NULL REFERENCES users(id)           ON DELETE CASCADE,
    role        TEXT        NOT NULL CHECK (role IN ('editor', 'viewer')),
    added_at    TIMESTAMPTZ NOT NULL DEFAULT now(),

    PRIMARY KEY (category_id, user_id)
);

CREATE INDEX IF NOT EXISTS idx_user_category_members_user ON user_category_members(user_id);

CREATE TABLE IF NOT EXISTS user_category_groups (
    category_id BIGINT      NOT NULL REFERENCES user_categories(id) ON DELETE CASCADE,
    group_id    BIGINT      NOT NULL REFERENCES groups(id)          ON DELETE CASCADE,
    role        TEXT        NOT NULL CHECK (role IN ('editor', 'viewer')),
    added_at    TIMESTAMPTZ NOT NULL DEFAULT now(),

    PRIMARY KEY (category_id, group_id)
);

CREATE INDEX IF NOT EXISTS idx_user_category_groups_group ON user_category_groups(group_id);

-- Where a person sorted a category that is shared with them; the owner's position is `user_categories.sort_order`.
CREATE TABLE IF NOT EXISTS user_category_positions (
    user_id     BIGINT NOT NULL REFERENCES users(id)           ON DELETE CASCADE,
    category_id BIGINT NOT NULL REFERENCES user_categories(id) ON DELETE CASCADE,
    sort_order  INT    NOT NULL,

    PRIMARY KEY (user_id, category_id)
);

CREATE INDEX IF NOT EXISTS idx_user_category_positions_category ON user_category_positions(category_id);

-- Who put the recipe into the category: their own access caps what the category passes on.
ALTER TABLE user_category_recipes ADD COLUMN IF NOT EXISTS added_by BIGINT REFERENCES users(id) ON DELETE CASCADE;
ALTER TABLE user_category_recipes ADD COLUMN IF NOT EXISTS added_at TIMESTAMPTZ NOT NULL DEFAULT now();
UPDATE user_category_recipes ucr SET added_by = uc.user_id
FROM user_categories uc
WHERE uc.id = ucr.category_id AND ucr.added_by IS NULL;
ALTER TABLE user_category_recipes ALTER COLUMN added_by SET NOT NULL;

-- A backend from before this migration, after a rollback, does not know the column. It only writes the owner's lists.
CREATE OR REPLACE FUNCTION user_category_recipes_default_added_by() RETURNS trigger AS $$
BEGIN
    SELECT user_id INTO NEW.added_by FROM user_categories WHERE id = NEW.category_id;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER user_category_recipes_default_added_by
    BEFORE INSERT ON user_category_recipes
    FOR EACH ROW WHEN (NEW.added_by IS NULL)
    EXECUTE FUNCTION user_category_recipes_default_added_by();

CREATE INDEX IF NOT EXISTS idx_user_category_recipes_recipe   ON user_category_recipes(recipe_id);
CREATE INDEX IF NOT EXISTS idx_user_category_recipes_added_by ON user_category_recipes(added_by);

-- The rows of `user_category_recipes` that count, with `rank`, the role the category can pass on (2 = editor,
-- 1 = viewer): the base role of the person who added the recipe, an owner counts as editor. A row counts while that
-- person is the category's owner or one of its participants (also through a group) and has a base role. What the owner
-- added without a base role (they see it only through another category) stays in their list with `rank` NULL and is
-- passed on to nobody.
-- Only `recipe_base_access` counts here, so access never travels through two categories and cannot form a circle.
-- OFFSET 0 keeps the planner from flattening the LATERAL part into a join that would evaluate the whole
-- `recipe_base_access`; this way it looks up one recipe and one person per row, and not even that for the common case
-- that people add their own recipes.
CREATE OR REPLACE VIEW category_active_recipes AS
SELECT ucr.category_id,
       ucr.recipe_id,
       ucr.position,
       uc.user_id AS owner_id,
       ucr.added_by,
       ucr.added_at,
       base.rank
FROM user_category_recipes ucr
JOIN user_categories uc ON uc.id = ucr.category_id
JOIN recipes r ON r.id = ucr.recipe_id
CROSS JOIN LATERAL (
    SELECT CASE WHEN r.owner_id = ucr.added_by THEN 2
                ELSE (SELECT CASE a.role WHEN 'viewer' THEN 1 ELSE 2 END
                      FROM recipe_base_access a
                      WHERE a.recipe_id = ucr.recipe_id AND a.user_id = ucr.added_by)
           END AS rank
    OFFSET 0
) base
WHERE (uc.user_id = ucr.added_by
       OR EXISTS (SELECT 1 FROM user_category_members m
                  WHERE m.category_id = ucr.category_id AND m.user_id = ucr.added_by)
       OR EXISTS (SELECT 1 FROM user_category_groups cg JOIN groups g ON g.id = cg.group_id
                  WHERE cg.category_id = ucr.category_id AND g.owner_id = ucr.added_by)
       OR EXISTS (SELECT 1 FROM user_category_groups cg JOIN group_members gm ON gm.group_id = cg.group_id
                  WHERE cg.category_id = ucr.category_id AND gm.user_id = ucr.added_by))
  AND (uc.user_id = ucr.added_by OR base.rank IS NOT NULL);

-- The one place that derives a user's role on a category: `owner`, `editor` or `viewer`, highest wins.
CREATE OR REPLACE VIEW category_access AS
SELECT p.category_id,
       p.user_id,
       (ARRAY['viewer', 'editor', 'owner'])[max(p.rank)] AS role
FROM (
    SELECT id, user_id, 3 FROM user_categories
    UNION ALL
    SELECT category_id, user_id, CASE role WHEN 'editor' THEN 2 ELSE 1 END FROM user_category_members
    UNION ALL
    SELECT cg.category_id, g.owner_id, CASE cg.role WHEN 'editor' THEN 2 ELSE 1 END
    FROM user_category_groups cg JOIN groups g ON g.id = cg.group_id
    UNION ALL
    SELECT cg.category_id, gm.user_id, CASE cg.role WHEN 'editor' THEN 2 ELSE 1 END
    FROM user_category_groups cg JOIN group_members gm ON gm.group_id = cg.group_id
) AS p(category_id, user_id, rank)
GROUP BY p.category_id, p.user_id;

-- The one place that derives a user's effective role on a recipe: `recipe_base_access` (019) plus shared categories,
-- highest role wins, `since` is the earliest access over all paths. Every access check, list and search reads this
-- view. Through a category nobody becomes the owner of a recipe; the category's owner counts as an editor there.
-- The person who added the recipe gets nothing from their own row: it could only date their access too early.
-- 019 leaves this view alone, so it never lacks the categories while the migrations re-run. The four category parts
-- are written out, not joined from `category_access`, so filters on the recipe and on the user reach the tables.
CREATE OR REPLACE VIEW recipe_access AS
SELECT p.recipe_id,
       p.user_id,
       (ARRAY['viewer', 'editor', 'owner'])[max(p.rank)] AS role,
       min(p.since) AS since
FROM (
    SELECT recipe_id, user_id, CASE role WHEN 'owner' THEN 3 WHEN 'editor' THEN 2 ELSE 1 END, since
    FROM recipe_base_access
    UNION ALL
    SELECT r.recipe_id, r.owner_id, r.rank, r.added_at
    FROM category_active_recipes r
    WHERE r.rank IS NOT NULL AND r.owner_id <> r.added_by
    UNION ALL
    SELECT r.recipe_id, m.user_id, LEAST(r.rank, CASE m.role WHEN 'editor' THEN 2 ELSE 1 END),
           GREATEST(r.added_at, m.added_at)
    FROM user_category_members m
    JOIN category_active_recipes r ON r.category_id = m.category_id
    WHERE r.rank IS NOT NULL AND m.user_id <> r.added_by
    UNION ALL
    SELECT r.recipe_id, g.owner_id, LEAST(r.rank, CASE cg.role WHEN 'editor' THEN 2 ELSE 1 END),
           GREATEST(r.added_at, cg.added_at)
    FROM user_category_groups cg
    JOIN groups g ON g.id = cg.group_id
    JOIN category_active_recipes r ON r.category_id = cg.category_id
    WHERE r.rank IS NOT NULL AND g.owner_id <> r.added_by
    UNION ALL
    SELECT r.recipe_id, gm.user_id, LEAST(r.rank, CASE cg.role WHEN 'editor' THEN 2 ELSE 1 END),
           GREATEST(r.added_at, cg.added_at, gm.added_at)
    FROM user_category_groups cg
    JOIN group_members gm ON gm.group_id = cg.group_id
    JOIN category_active_recipes r ON r.category_id = cg.category_id
    WHERE r.rank IS NOT NULL AND gm.user_id <> r.added_by
) AS p(recipe_id, user_id, rank, since)
GROUP BY p.recipe_id, p.user_id;

-- Every share of a recipe through a category, one row per receiving person or group, with the role it passes on
-- (`categoryShare`, the filters `shareStates` and `group`). `group_id` is NULL for people.
CREATE OR REPLACE VIEW recipe_category_shares AS
SELECT r.recipe_id,
       r.category_id,
       s.group_id,
       (ARRAY['viewer', 'editor'])[LEAST(r.rank, s.rank)] AS role
FROM category_active_recipes r
CROSS JOIN LATERAL (
    SELECT NULL::bigint, 2 WHERE r.owner_id <> r.added_by
    UNION ALL
    SELECT NULL::bigint, CASE m.role WHEN 'editor' THEN 2 ELSE 1 END
    FROM user_category_members m
    WHERE m.category_id = r.category_id AND m.user_id <> r.added_by
    UNION ALL
    SELECT cg.group_id, CASE cg.role WHEN 'editor' THEN 2 ELSE 1 END
    FROM user_category_groups cg
    WHERE cg.category_id = r.category_id
) AS s(group_id, rank)
WHERE r.rank IS NOT NULL;

-- Version bumps (025) for `categoryShare`. They may bump a recipe whose value stays the same; categories nobody shares
-- and pure reordering bump nothing. The recipes are locked in id order first, so two statements cannot deadlock; a
-- transaction with several such statements locks its recipes up front (`PUT /categories/{id}/recipes`).
-- The triggers on shares and on recipe rows lock the category before they look at the other table: of two concurrent
-- transactions, one sharing the category and one adding a recipe, the second then sees what the first did.
CREATE OR REPLACE FUNCTION lock_categories(ids BIGINT[]) RETURNS void AS $$
BEGIN
    PERFORM 1 FROM user_categories WHERE id = ANY(ids) ORDER BY id FOR NO KEY UPDATE;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION recipes_bump_sync_versions(ids BIGINT[]) RETURNS void AS $$
BEGIN
    PERFORM 1 FROM recipes WHERE id = ANY(ids) ORDER BY id FOR NO KEY UPDATE;
    UPDATE recipes SET sync_version = sync_version + 1 WHERE id = ANY(ids);
END;
$$ LANGUAGE plpgsql;

-- `user_category_members`, `user_category_groups`: every recipe of the category.
CREATE OR REPLACE FUNCTION category_shares_bump_sync_version() RETURNS trigger AS $$
DECLARE
    categories BIGINT[];
BEGIN
    IF TG_OP = 'INSERT' THEN
        SELECT array_agg(DISTINCT category_id) INTO categories FROM new_rows;
    ELSIF TG_OP = 'DELETE' THEN
        SELECT array_agg(DISTINCT category_id) INTO categories FROM old_rows;
    ELSE
        SELECT array_agg(DISTINCT category_id) INTO categories
        FROM (SELECT category_id FROM new_rows UNION SELECT category_id FROM old_rows) c;
    END IF;
    PERFORM lock_categories(categories);
    PERFORM recipes_bump_sync_versions(ARRAY(
        SELECT DISTINCT recipe_id FROM user_category_recipes WHERE category_id = ANY(categories)));
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

-- `user_category_recipes`: only in shared categories, and on UPDATE only when `added_by` changed.
CREATE OR REPLACE FUNCTION category_recipes_bump_sync_version() RETURNS trigger AS $$
DECLARE
    ids BIGINT[];
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM lock_categories(ARRAY(SELECT DISTINCT category_id FROM new_rows));
        ids := ARRAY(SELECT DISTINCT n.recipe_id FROM new_rows n
                     WHERE EXISTS (SELECT 1 FROM user_category_members m WHERE m.category_id = n.category_id)
                        OR EXISTS (SELECT 1 FROM user_category_groups g WHERE g.category_id = n.category_id));
    ELSIF TG_OP = 'DELETE' THEN
        PERFORM lock_categories(ARRAY(SELECT DISTINCT category_id FROM old_rows));
        ids := ARRAY(SELECT DISTINCT o.recipe_id FROM old_rows o
                     WHERE EXISTS (SELECT 1 FROM user_category_members m WHERE m.category_id = o.category_id)
                        OR EXISTS (SELECT 1 FROM user_category_groups g WHERE g.category_id = o.category_id));
    ELSE
        ids := ARRAY(SELECT DISTINCT n.recipe_id
                     FROM new_rows n JOIN old_rows o USING (category_id, recipe_id)
                     WHERE n.added_by <> o.added_by
                       AND (EXISTS (SELECT 1 FROM user_category_members m WHERE m.category_id = n.category_id)
                         OR EXISTS (SELECT 1 FROM user_category_groups g WHERE g.category_id = n.category_id)));
    END IF;
    PERFORM recipes_bump_sync_versions(ids);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

-- `group_members`: who joins or leaves a group may gain or lose what makes the recipes they added count, either the
-- access to the recipe or their part in the category.
CREATE OR REPLACE FUNCTION group_members_bump_category_recipes() RETURNS trigger AS $$
DECLARE
    ids BIGINT[];
BEGIN
    IF TG_OP = 'INSERT' THEN
        ids := ARRAY(SELECT DISTINCT ucr.recipe_id
                     FROM new_rows c JOIN user_category_recipes ucr ON ucr.added_by = c.user_id
                     WHERE EXISTS (SELECT 1 FROM user_category_groups g
                                   WHERE g.category_id = ucr.category_id AND g.group_id = c.group_id)
                        OR (EXISTS (SELECT 1 FROM recipe_groups rg
                                    WHERE rg.recipe_id = ucr.recipe_id AND rg.group_id = c.group_id)
                            AND (EXISTS (SELECT 1 FROM user_category_members m WHERE m.category_id = ucr.category_id)
                              OR EXISTS (SELECT 1 FROM user_category_groups g WHERE g.category_id = ucr.category_id))));
    ELSE
        ids := ARRAY(SELECT DISTINCT ucr.recipe_id
                     FROM old_rows c JOIN user_category_recipes ucr ON ucr.added_by = c.user_id
                     WHERE EXISTS (SELECT 1 FROM user_category_groups g
                                   WHERE g.category_id = ucr.category_id AND g.group_id = c.group_id)
                        OR (EXISTS (SELECT 1 FROM recipe_groups rg
                                    WHERE rg.recipe_id = ucr.recipe_id AND rg.group_id = c.group_id)
                            AND (EXISTS (SELECT 1 FROM user_category_members m WHERE m.category_id = ucr.category_id)
                              OR EXISTS (SELECT 1 FROM user_category_groups g WHERE g.category_id = ucr.category_id))));
    END IF;
    PERFORM recipes_bump_sync_versions(ids);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

-- Deleting a category or an account takes shares and recipe rows away in one cascade, and the triggers above only fire
-- after all of it, when nothing tells any more that the category was shared. So these bump before the delete.
CREATE OR REPLACE FUNCTION deleted_category_bumps_sync_version() RETURNS trigger AS $$
BEGIN
    PERFORM recipes_bump_sync_versions(ARRAY(
        SELECT recipe_id FROM recipe_category_shares WHERE category_id = OLD.id));
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER user_categories_sync_version_del
    BEFORE DELETE ON user_categories
    FOR EACH ROW EXECUTE FUNCTION deleted_category_bumps_sync_version();

CREATE OR REPLACE FUNCTION deleted_user_bumps_category_recipes() RETURNS trigger AS $$
BEGIN
    PERFORM recipes_bump_sync_versions(ARRAY(
        SELECT s.recipe_id
        FROM category_access a JOIN recipe_category_shares s ON s.category_id = a.category_id
        WHERE a.user_id = OLD.id));
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER users_sync_version_del
    BEFORE DELETE ON users
    FOR EACH ROW EXECUTE FUNCTION deleted_user_bumps_category_recipes();

DO $$
DECLARE
    t RECORD;
BEGIN
    FOR t IN SELECT * FROM (VALUES
        ('user_category_members', 'category_shares_bump_sync_version', true),
        ('user_category_groups', 'category_shares_bump_sync_version', true),
        ('user_category_recipes', 'category_recipes_bump_sync_version', true),
        ('group_members', 'group_members_bump_category_recipes', false)
    ) AS v(tbl, fn, on_update)
    LOOP
        EXECUTE format('CREATE OR REPLACE TRIGGER %I AFTER INSERT ON %I
                        REFERENCING NEW TABLE AS new_rows
                        FOR EACH STATEMENT EXECUTE FUNCTION %I()',
                       t.tbl || '_sync_version_ins', t.tbl, t.fn);
        EXECUTE format('CREATE OR REPLACE TRIGGER %I AFTER DELETE ON %I
                        REFERENCING OLD TABLE AS old_rows
                        FOR EACH STATEMENT EXECUTE FUNCTION %I()',
                       t.tbl || '_sync_version_del', t.tbl, t.fn);
        IF t.on_update THEN
            EXECUTE format('CREATE OR REPLACE TRIGGER %I AFTER UPDATE ON %I
                            REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
                            FOR EACH STATEMENT EXECUTE FUNCTION %I()',
                           t.tbl || '_sync_version_upd', t.tbl, t.fn);
        END IF;
    END LOOP;
END
$$;
