-- Public read-only links to a category (Foodly-FE #872), with the rules of `recipe_public_links` (020). They belong to
-- the category, so they stay valid when it gets a new owner.

CREATE TABLE IF NOT EXISTS category_public_links (
    id          BIGSERIAL   PRIMARY KEY,
    category_id BIGINT      NOT NULL REFERENCES user_categories(id) ON DELETE CASCADE,
    token       TEXT        NOT NULL UNIQUE,
    created_by  BIGINT      REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ,
    revoked_at  TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_category_public_links_category ON category_public_links(category_id);
