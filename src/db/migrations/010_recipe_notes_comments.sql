-- Private per-user notes and shared comments on recipes (Foodly-FE #477).
-- Both go away with the recipe or the user.

CREATE TABLE IF NOT EXISTS recipe_notes (
    recipe_id  BIGINT      NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    user_id    BIGINT      NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    text       TEXT        NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (recipe_id, user_id)
);

CREATE TABLE IF NOT EXISTS recipe_comments (
    id         BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    recipe_id  BIGINT      NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    user_id    BIGINT      NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    text       TEXT        NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS recipe_comments_recipe_created_idx
    ON recipe_comments (recipe_id, created_at, id);
