-- Meal planner (Foodly-FE #658): entries per local calendar day and meal, in a personal plan or a
-- group's plan. An entry is a recipe or a free text. `date` is a DATE on purpose: the plan is about
-- the user's calendar day, there is no time zone to convert.
--
-- Group entries go with the group, all entries go with their recipe; personal entries go with
-- their user. `created_by` is only shown, so a deleted author leaves the entry in place.
-- `position` orders entries within one plan, day and meal; it is not unique, ties fall back to
-- the id, so two people appending at the same moment never fail.

CREATE TABLE IF NOT EXISTS meal_plan_entries (
    id          BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id     BIGINT REFERENCES users(id) ON DELETE CASCADE,
    group_id    BIGINT REFERENCES groups(id) ON DELETE CASCADE,
    date        DATE        NOT NULL,
    meal        TEXT        NOT NULL,
    position    INT         NOT NULL,
    recipe_id   BIGINT REFERENCES recipes(id) ON DELETE CASCADE,
    text        TEXT,
    servings    NUMERIC(6,2),
    created_by  BIGINT REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT meal_plan_entries_plan_check CHECK (num_nonnulls(user_id, group_id) = 1),
    CONSTRAINT meal_plan_entries_content_check CHECK (num_nonnulls(recipe_id, text) = 1),
    CONSTRAINT meal_plan_entries_meal_check CHECK (meal IN ('breakfast', 'lunch', 'dinner')),
    CONSTRAINT meal_plan_entries_text_check
        CHECK (text IS NULL OR char_length(text) BETWEEN 1 AND 120),
    CONSTRAINT meal_plan_entries_servings_check CHECK (servings > 0)
);

CREATE INDEX IF NOT EXISTS idx_meal_plan_entries_user_date
    ON meal_plan_entries (user_id, date) WHERE user_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_meal_plan_entries_group_date
    ON meal_plan_entries (group_id, date) WHERE group_id IS NOT NULL;
-- For the cascade when a recipe is deleted.
CREATE INDEX IF NOT EXISTS idx_meal_plan_entries_recipe ON meal_plan_entries (recipe_id);
