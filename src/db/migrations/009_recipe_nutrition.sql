-- Nutrition per serving as entered or imported on the client
-- ({ kcal, fat, carbs, protein, sugar?, fiber?, salt? }); NULL = none.
ALTER TABLE recipes ADD COLUMN IF NOT EXISTS nutrition JSONB;
