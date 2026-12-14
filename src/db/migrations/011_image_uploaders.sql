-- Who has uploaded an image's bytes (Foodly-FE #496).
--
-- Images are content-addressed: re-uploading identical bytes returns the
-- existing row and keeps its first owner. A recipe may only reference images
-- the user owns or has uploaded themselves, so the second uploader of the same
-- photo (e.g. two users importing the same recipe page) is recorded here.

CREATE TABLE IF NOT EXISTS image_uploaders (
    image_id BIGINT NOT NULL REFERENCES images(id) ON DELETE CASCADE,
    user_id  BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (image_id, user_id)
);

CREATE INDEX IF NOT EXISTS idx_image_uploaders_user ON image_uploaders(user_id);

INSERT INTO image_uploaders (image_id, user_id)
SELECT id, owner_id FROM images WHERE owner_id IS NOT NULL
ON CONFLICT DO NOTHING;
