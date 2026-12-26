-- Tag variants (Foodly-FE #763, #695): a tag is a name plus an optional icon ref, its id is derived from both:
-- `Name` without an icon, `Name~ref` with one (`Vegan~fluent:1f331`). Existing ids stay as they are (name = id,
-- no icon), also legacy ids that already contain `~`. The lower(id) index stays unique, so (lower(name), icon) is too.
-- 030 was the data-only step `030_tag_tokens` (src/db/mod.rs), hence 031.

ALTER TABLE tags ADD COLUMN IF NOT EXISTS name TEXT;
ALTER TABLE tags ADD COLUMN IF NOT EXISTS icon TEXT;

-- Writers that only know the id (tests, the 029 rename, later renames by id) get name and icon derived from it: split
-- at the first `~` only if what follows is a valid ref, otherwise the whole id is the name. Recipe saves set both.
CREATE OR REPLACE FUNCTION tags_derive_name_icon() RETURNS trigger AS $$
DECLARE
    tilde INT;
    ref TEXT;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF NEW.id IS NOT DISTINCT FROM OLD.id
           OR NEW.name IS DISTINCT FROM OLD.name OR NEW.icon IS DISTINCT FROM OLD.icon THEN
            RETURN NEW;
        END IF;
    ELSIF NEW.name IS NOT NULL THEN
        RETURN NEW;
    END IF;
    tilde := strpos(NEW.id, '~');
    ref := CASE WHEN tilde > 0 THEN substr(NEW.id, tilde + 1) END;
    IF ref ~ '^((lucide|tabler|fluent):[a-z0-9-]{1,64}|svg:[0-9a-f]{64})$' THEN
        NEW.name := substr(NEW.id, 1, tilde - 1);
        NEW.icon := ref;
    ELSE
        NEW.name := NEW.id;
        NEW.icon := NULL;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE TRIGGER tags_derive_name_icon
    BEFORE INSERT OR UPDATE ON tags
    FOR EACH ROW EXECUTE FUNCTION tags_derive_name_icon();

UPDATE tags SET name = id WHERE name IS NULL;
ALTER TABLE tags ALTER COLUMN name SET NOT NULL;

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'tags_id_name_icon_check') THEN
        ALTER TABLE tags ADD CONSTRAINT tags_id_name_icon_check
            CHECK (id = name || coalesce('~' || icon, ''));
    END IF;
END
$$;
