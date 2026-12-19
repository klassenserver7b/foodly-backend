-- One-off data migration: every user who has no category yet gets "Favoriten"
-- (new users get it from POST /auth/register).
--
-- Migrations re-run on every startup, so "users without categories" alone is
-- not enough: a user who deleted Favoriten would get it back on the next
-- restart. The claim row in data_migrations makes this run exactly once; the
-- INSERT only runs when the claim inserted a row.

CREATE TABLE IF NOT EXISTS data_migrations (
    name       TEXT        PRIMARY KEY,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

WITH claim AS (
    INSERT INTO data_migrations (name) VALUES ('008_default_favorites')
    ON CONFLICT (name) DO NOTHING
    RETURNING name
)
INSERT INTO user_categories (user_id, name, sort_order, color)
SELECT u.id, 'Favoriten', 0, '#e11d48'
FROM users u, claim
WHERE NOT EXISTS (SELECT 1 FROM user_categories c WHERE c.user_id = u.id);
