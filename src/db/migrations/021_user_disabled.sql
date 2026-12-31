-- Admins can disable an account (Foodly-FE #602): no login, no refresh, and
-- running access tokens are rejected. NULL = active; existing users stay active.
ALTER TABLE users ADD COLUMN IF NOT EXISTS disabled_at TIMESTAMPTZ;
