-- Own slots per plan of the meal planner (Foodly-FE #841): each personal plan and each group's plan has
-- 1 to 12 slots, an entry points to one or to none („Überlegung“). `meal` stays as the view for apps from
-- before the slots; `standard_meal` marks the slot such an app means with it, also after a rename.
--
-- `position` orders the slots of a plan, `time` is a local wall clock time. The name is unique per plan
-- without regard to case, which the code checks (lower() here would follow the database's locale). That
-- an entry's slot is one of its own plan is checked in the code, too.

CREATE TABLE IF NOT EXISTS meal_slots (
    id               BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id          BIGINT REFERENCES users(id) ON DELETE CASCADE,
    group_id         BIGINT REFERENCES groups(id) ON DELETE CASCADE,
    name             TEXT        NOT NULL,
    icon             TEXT        NOT NULL,
    color            TEXT        NOT NULL,
    position         INT         NOT NULL,
    time             TEXT,
    default_servings NUMERIC(6,2),
    standard_meal    TEXT,
    CONSTRAINT meal_slots_plan_check CHECK (num_nonnulls(user_id, group_id) = 1),
    CONSTRAINT meal_slots_name_check CHECK (char_length(name) BETWEEN 1 AND 30),
    CONSTRAINT meal_slots_color_check CHECK (color ~ '^#[0-9a-f]{6}$'),
    CONSTRAINT meal_slots_time_check CHECK (time ~ '^([01][0-9]|2[0-3]):[0-5][0-9]$'),
    CONSTRAINT meal_slots_default_servings_check CHECK (default_servings > 0),
    CONSTRAINT meal_slots_standard_meal_check
        CHECK (standard_meal IN ('breakfast', 'lunch', 'dinner')),
    CONSTRAINT meal_slots_user_standard_meal_unique UNIQUE (user_id, standard_meal),
    CONSTRAINT meal_slots_group_standard_meal_unique UNIQUE (group_id, standard_meal)
);

CREATE INDEX IF NOT EXISTS idx_meal_slots_user ON meal_slots (user_id) WHERE user_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_meal_slots_group ON meal_slots (group_id) WHERE group_id IS NOT NULL;

-- SET NULL: an entry outlives its slot as an „Überlegung“.
ALTER TABLE meal_plan_entries
    ADD COLUMN IF NOT EXISTS slot_id BIGINT REFERENCES meal_slots(id) ON DELETE SET NULL;
CREATE INDEX IF NOT EXISTS idx_meal_plan_entries_slot ON meal_plan_entries (slot_id);

-- What a new plan starts with, here and for new users and groups (api/rest/meal_slots.rs).
CREATE OR REPLACE VIEW default_meal_slots (name, icon, color, position, standard_meal) AS
VALUES ('Frühstück', 'lucide:coffee', '#f59e0b', 0, 'breakfast'),
       ('Mittag', 'lucide:sun', '#10b981', 1, 'lunch'),
       ('Abend', 'lucide:moon', '#7c3aed', 2, 'dinner');

-- Existing plans. No claim row as in 008: a plan's last slot cannot be deleted, so a plan without slots
-- is one from before them. Only the entries of such a plan are filled; elsewhere an empty slot_id is an
-- „Überlegung“ and has to stay one.
WITH plans AS (
    SELECT u.id AS user_id, NULL::bigint AS group_id FROM users u
    WHERE NOT EXISTS (SELECT 1 FROM meal_slots s WHERE s.user_id = u.id)
    UNION ALL
    SELECT NULL, g.id FROM groups g
    WHERE NOT EXISTS (SELECT 1 FROM meal_slots s WHERE s.group_id = g.id)
), created AS (
    INSERT INTO meal_slots (user_id, group_id, name, icon, color, position, standard_meal)
    SELECT p.user_id, p.group_id, d.name, d.icon, d.color, d.position, d.standard_meal
    FROM plans p CROSS JOIN default_meal_slots d
    RETURNING id, user_id, group_id, standard_meal
)
UPDATE meal_plan_entries e
SET slot_id = c.id
FROM created c
WHERE (e.user_id = c.user_id OR e.group_id = c.group_id)
  AND e.meal = c.standard_meal;
