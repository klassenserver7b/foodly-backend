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

-- A user's role on a recipe through ownership, direct shares and group shares, highest role wins
-- (owner > editor > viewer). `since` is the earliest access over all paths.
-- Access checks read `recipe_access`, which adds shared categories (036, Foodly-FE #870). Until then this migration
-- created `recipe_access` itself. It must not do so any more: migrations re-run on every start, one transaction each,
-- and access through categories would be missing until 036 has run.
-- A later change to this view's columns needs DROP VIEW ... CASCADE in the new migration and `DROP VIEW IF EXISTS`
-- plus the views on top of it here, or re-running 019 fails on start.
CREATE OR REPLACE VIEW recipe_base_access AS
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
