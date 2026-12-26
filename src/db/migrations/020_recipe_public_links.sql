-- Public read-only links to a recipe (Foodly-FE #515). The token is stored in
-- clear so an active link can be copied again; it only reads one recipe and is
-- secured by revocation and expiry. Links belong to the recipe, not to their
-- creator: they stay valid when the creator loses access.

CREATE TABLE IF NOT EXISTS recipe_public_links (
    id         BIGSERIAL   PRIMARY KEY,
    recipe_id  BIGINT      NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    token      TEXT        NOT NULL UNIQUE,
    created_by BIGINT      REFERENCES users(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ,
    revoked_at TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_recipe_public_links_recipe ON recipe_public_links(recipe_id);
