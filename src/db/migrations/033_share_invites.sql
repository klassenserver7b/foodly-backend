-- Invite links (Foodly-FE #868): whoever accepts one gets its role on the recipe, as a direct editor or viewer. Like
-- `recipe_public_links` (020) the token is stored in clear so an active link can be copied again, and a link belongs to
-- the recipe, not to its creator. `category_id` is here for invites to categories (Foodly-FE #872); no route uses it yet.

CREATE TABLE IF NOT EXISTS share_invites (
    id          BIGSERIAL   PRIMARY KEY,
    recipe_id   BIGINT      REFERENCES recipes(id)         ON DELETE CASCADE,
    category_id BIGINT      REFERENCES user_categories(id) ON DELETE CASCADE,
    role        TEXT        NOT NULL CHECK (role IN ('editor', 'viewer')),
    token       TEXT        NOT NULL UNIQUE,
    created_by  BIGINT      REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ,
    revoked_at  TIMESTAMPTZ,
    max_uses    INT         CHECK (max_uses BETWEEN 1 AND 100),

    CHECK (num_nonnulls(recipe_id, category_id) = 1)
);

CREATE INDEX IF NOT EXISTS idx_share_invites_recipe   ON share_invites(recipe_id);
CREATE INDEX IF NOT EXISTS idx_share_invites_category ON share_invites(category_id);

-- Who redeemed an invite. The row stays when the person leaves or is removed, so the same link does not let them back in.
CREATE TABLE IF NOT EXISTS share_invite_uses (
    invite_id   BIGINT      NOT NULL REFERENCES share_invites(id) ON DELETE CASCADE,
    user_id     BIGINT      NOT NULL REFERENCES users(id)         ON DELETE CASCADE,
    accepted_at TIMESTAMPTZ NOT NULL DEFAULT now(),

    PRIMARY KEY (invite_id, user_id)
);

CREATE INDEX IF NOT EXISTS idx_share_invite_uses_user ON share_invite_uses(user_id);
