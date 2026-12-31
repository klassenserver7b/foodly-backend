-- Free tags (Foodly-FE #567): recipe saves create unknown tags, and a tag's
-- identity is case-insensitive ("vegan" and "Vegan" are the same tag).
--
-- Tags that already collide case-insensitively are merged first, or the unique
-- index below could not be built: the curated one (with an icon) wins, else
-- the smallest id. Recipes of the losers move to the winner. Re-running is a
-- no-op because no collisions are left afterwards.
--
-- `svg` is read through to_jsonb: 040 drops the column, and this file still runs on every start.

WITH ranked AS (
    SELECT id,
           first_value(id) OVER (
               PARTITION BY lower(id)
               ORDER BY (to_jsonb(tags) ->> 'svg' IS NULL), id
           ) AS winner
    FROM tags
),
losers AS (
    SELECT id, winner FROM ranked WHERE id <> winner
),
moved AS (
    INSERT INTO recipe_tags (recipe_id, tag_id, position)
    SELECT rt.recipe_id, l.winner, min(rt.position)
    FROM recipe_tags rt
    JOIN losers l ON l.id = rt.tag_id
    GROUP BY rt.recipe_id, l.winner
    ON CONFLICT (recipe_id, tag_id) DO NOTHING
)
-- Cascades to the losers' recipe_tags rows.
DELETE FROM tags WHERE id IN (SELECT id FROM losers);

CREATE UNIQUE INDEX IF NOT EXISTS tags_lower_id_key ON tags (lower(id));

-- GET /tags counts recipes per tag.
CREATE INDEX IF NOT EXISTS idx_recipe_tags_tag ON recipe_tags(tag_id);
