-- Recipes shared with groups (Foodly-FE #598), replacing decision F1 a: every
-- current person of the group (owner and members) gets the group's role.

CREATE TABLE IF NOT EXISTS recipe_groups (
    recipe_id BIGINT      NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    group_id  BIGINT      NOT NULL REFERENCES groups(id)  ON DELETE CASCADE,
    role      TEXT        NOT NULL CHECK (role IN ('editor', 'viewer')),
    added_at  TIMESTAMPTZ NOT NULL DEFAULT now(),

    PRIMARY KEY (recipe_id, group_id)
);

CREATE INDEX IF NOT EXISTS idx_recipe_groups_group ON recipe_groups(group_id);

-- When a member joined, so a group share counts for them from then on
-- (`myAccessSince`). Rows from before this migration get its run time.
ALTER TABLE group_members ADD COLUMN IF NOT EXISTS added_at TIMESTAMPTZ NOT NULL DEFAULT now();

-- The one place that derives a user's effective role on a recipe: owner,
-- direct editor/viewer and every group share, highest role wins
-- (owner > editor > viewer). `since` is the earliest access over all paths.
-- Every access check, list and search reads this view.
-- Migrations re-run on every start: a later change to this view's columns must
-- DROP VIEW IF EXISTS and CREATE it in the new migration and change this one to
-- `DROP VIEW IF EXISTS recipe_access;`, or re-running 019 fails on start.
CREATE OR REPLACE VIEW recipe_access AS
SELECT p.recipe_id,
       p.user_id,
       (ARRAY['viewer', 'editor', 'owner'])[max(p.rank)] AS role,
       min(p.since) AS since
FROM (
    SELECT id, owner_id, 3, created_at FROM recipes
    UNION ALL
    SELECT recipe_id, user_id, 2, added_at FROM recipe_editors
    UNION ALL
    SELECT recipe_id, user_id, 1, added_at FROM recipe_viewers
    UNION ALL
    SELECT rg.recipe_id, g.owner_id, CASE rg.role WHEN 'editor' THEN 2 ELSE 1 END, rg.added_at
    FROM recipe_groups rg JOIN groups g ON g.id = rg.group_id
    UNION ALL
    SELECT rg.recipe_id, gm.user_id, CASE rg.role WHEN 'editor' THEN 2 ELSE 1 END,
           GREATEST(rg.added_at, gm.added_at)
    FROM recipe_groups rg JOIN group_members gm ON gm.group_id = rg.group_id
) AS p(recipe_id, user_id, rank, since)
GROUP BY p.recipe_id, p.user_id;
