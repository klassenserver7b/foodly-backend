-- Refresh-token families (Foodly-FE #501): every login starts a family, every
-- rotation adds a token to it. Rotated tokens stay as "used" until the family
-- expires, so a replayed one can be recognised and the whole family revoked.

ALTER TABLE refresh_tokens ADD COLUMN IF NOT EXISTS family_id TEXT;
ALTER TABLE refresh_tokens ADD COLUMN IF NOT EXISTS family_expires_at TIMESTAMPTZ;
ALTER TABLE refresh_tokens ADD COLUMN IF NOT EXISTS used_at TIMESTAMPTZ;

-- Tokens from before this migration: each becomes its own family. The 90 days
-- count from the token's creation (its last rotation), not from the original
-- login, which is no longer known.
UPDATE refresh_tokens SET family_id = encode(gen_random_bytes(16), 'hex') WHERE family_id IS NULL;
UPDATE refresh_tokens SET family_expires_at = created_at + interval '90 days'
    WHERE family_expires_at IS NULL;

ALTER TABLE refresh_tokens ALTER COLUMN family_id SET NOT NULL;
ALTER TABLE refresh_tokens ALTER COLUMN family_expires_at SET NOT NULL;
-- The application always sets both; the defaults only keep inserts from a
-- binary older than this migration working during a deploy (a new family each).
ALTER TABLE refresh_tokens ALTER COLUMN family_id SET DEFAULT encode(gen_random_bytes(16), 'hex');
ALTER TABLE refresh_tokens ALTER COLUMN family_expires_at SET DEFAULT now() + interval '90 days';

CREATE INDEX IF NOT EXISTS idx_refresh_tokens_family ON refresh_tokens(family_id);
