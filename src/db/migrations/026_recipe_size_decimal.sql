-- Recipe size (Foodly-FE #634): servings as a decimal (2.5) and a reference size or form next to them
-- ("4 {Portionen} · 1 Auflaufform (30×20 cm)"). `size_number`/`size_text` keep their meaning
-- (number + unit label, or NULL + fixed text); `size_note` is display only and never scaled.

-- Converted once, guarded by the current type because every migration runs on every start.
-- Integers convert exactly. Values the new column cannot hold were never meaningful servings
-- (the API accepted any integer before): <= 0 would violate the check below, >= 10000 would
-- overflow NUMERIC(6,2). They become NULL ("no scaling", the size text stays) instead of failing
-- the start.
DO $$
BEGIN
    IF (SELECT data_type FROM information_schema.columns
        WHERE table_schema = current_schema() AND table_name = 'recipes'
          AND column_name = 'size_number') = 'integer' THEN
        UPDATE recipes SET size_number = NULL WHERE size_number <= 0 OR size_number >= 10000;
        ALTER TABLE recipes ALTER COLUMN size_number TYPE NUMERIC(6,2) USING size_number::numeric;
    END IF;
END $$;

-- Added once, not dropped and re-added on every start: that would rescan all recipes each time.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'recipes_size_number_check') THEN
        ALTER TABLE recipes ADD CONSTRAINT recipes_size_number_check CHECK (size_number > 0);
    END IF;
END $$;

ALTER TABLE recipes ADD COLUMN IF NOT EXISTS size_note TEXT;
