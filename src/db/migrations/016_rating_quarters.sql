-- Ratings in quarter steps, 1.00–5.00 (Foodly-FE #534). Stored as an integer
-- count of quarters (4–20) so no NUMERIC mapping is needed; the API divides by 4.
-- Existing whole-star ratings are converted exactly (rating * 4).
--
-- The DO block runs only while the old `rating` column still exists, so the
-- conversion happens once although migrations re-run on every start. It is a
-- single statement, so rename and conversion commit together or not at all.
-- The old CHECK (1–5) moves along with the rename and has to go before the
-- values are multiplied.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'user_ratings'
          AND column_name = 'rating'
    ) THEN
        ALTER TABLE user_ratings DROP CONSTRAINT IF EXISTS user_ratings_rating_check;
        ALTER TABLE user_ratings RENAME COLUMN rating TO rating_quarters;
        UPDATE user_ratings SET rating_quarters = rating_quarters * 4;
    END IF;
END $$;

ALTER TABLE user_ratings DROP CONSTRAINT IF EXISTS user_ratings_rating_quarters_check;
ALTER TABLE user_ratings ADD CONSTRAINT user_ratings_rating_quarters_check
    CHECK (rating_quarters BETWEEN 4 AND 20);

-- Manual rollback (there are no down migrations; remove 016 from MIGRATIONS
-- first). Quarter ratings are rounded to whole stars:
--   ALTER TABLE user_ratings DROP CONSTRAINT user_ratings_rating_quarters_check;
--   UPDATE user_ratings SET rating_quarters = round(rating_quarters / 4.0);
--   ALTER TABLE user_ratings RENAME COLUMN rating_quarters TO rating;
--   ALTER TABLE user_ratings ADD CONSTRAINT user_ratings_rating_check
--       CHECK (rating >= 1 AND rating <= 5);
