-- Single-use invite codes gating POST /auth/register (REGISTRATION_MODE=invite).
-- A code is used once used_at is set; used_by becomes NULL if that user is
-- deleted, but the code stays used.

CREATE TABLE IF NOT EXISTS invite_codes (
    code       TEXT        PRIMARY KEY,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    note       TEXT,
    used_by    BIGINT      REFERENCES users(id) ON DELETE SET NULL,
    used_at    TIMESTAMPTZ
);
