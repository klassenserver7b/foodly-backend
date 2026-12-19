-- File size per image for the per-user storage quota (Foodly-FE #499).
-- Images uploaded before this column existed count as 0 bytes.

ALTER TABLE images ADD COLUMN IF NOT EXISTS size_bytes BIGINT NOT NULL DEFAULT 0;
