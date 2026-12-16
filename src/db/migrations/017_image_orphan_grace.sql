-- Grace period for the orphaned-image cleanup (Foodly-FE #554).
--
-- The cleanup only deletes an unreferenced image once both its last upload
-- (`images.uploaded_at`, refreshed by re-uploads of the same bytes) and its
-- last release (`image_releases`: a recipe or profile picture dropped it) are
-- older than the grace period, so an edit still in progress elsewhere (another
-- device, the offline queue) can re-attach an image that was just removed.
--
-- Rows that existed before this migration get its time as `uploaded_at`, i.e.
-- they are only collected one grace period after the deploy.

ALTER TABLE images ADD COLUMN IF NOT EXISTS uploaded_at TIMESTAMPTZ NOT NULL DEFAULT now();

-- Append-only on purpose (no foreign key, no update of `images`): recording a
-- release must not lock image rows, or concurrent recipe saves, deletes and
-- profile-picture swaps could deadlock on them. The cleanup prunes old entries.
CREATE TABLE IF NOT EXISTS image_releases (
    image_id    BIGINT      NOT NULL,
    released_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_image_releases_image ON image_releases(image_id, released_at);

-- The cleanup's reference checks look images up from these sides.
CREATE INDEX IF NOT EXISTS idx_recipe_images_image ON recipe_images(image_id);
CREATE INDEX IF NOT EXISTS idx_recipes_main_image ON recipes(main_image_id);
CREATE INDEX IF NOT EXISTS idx_users_profile_picture ON users(profile_picture);

-- Gallery entries removed by a save (which replaces them all) or by a recipe
-- delete (cascade).
CREATE OR REPLACE FUNCTION recipe_images_record_release() RETURNS trigger AS $$
BEGIN
    INSERT INTO image_releases (image_id) SELECT DISTINCT image_id FROM released;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER recipe_images_record_release
    AFTER DELETE ON recipe_images
    REFERENCING OLD TABLE AS released
    FOR EACH STATEMENT EXECUTE FUNCTION recipe_images_record_release();

CREATE OR REPLACE FUNCTION recipes_record_main_image_release() RETURNS trigger AS $$
BEGIN
    INSERT INTO image_releases (image_id) VALUES (OLD.main_image_id);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER recipes_record_main_image_change
    AFTER UPDATE OF main_image_id ON recipes
    FOR EACH ROW
    WHEN (OLD.main_image_id IS NOT NULL AND OLD.main_image_id IS DISTINCT FROM NEW.main_image_id)
    EXECUTE FUNCTION recipes_record_main_image_release();

CREATE OR REPLACE TRIGGER recipes_record_main_image_delete
    AFTER DELETE ON recipes
    FOR EACH ROW
    WHEN (OLD.main_image_id IS NOT NULL)
    EXECUTE FUNCTION recipes_record_main_image_release();

CREATE OR REPLACE FUNCTION users_record_profile_picture_release() RETURNS trigger AS $$
BEGIN
    INSERT INTO image_releases (image_id)
    SELECT id FROM images WHERE hash = OLD.profile_picture;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER users_record_profile_picture_release
    AFTER UPDATE OF profile_picture ON users
    FOR EACH ROW
    WHEN (OLD.profile_picture IS NOT NULL AND OLD.profile_picture IS DISTINCT FROM NEW.profile_picture)
    EXECUTE FUNCTION users_record_profile_picture_release();
