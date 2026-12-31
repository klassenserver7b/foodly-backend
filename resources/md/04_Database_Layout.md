# 04 - Database Layout (PostgreSQL)

This document defines the PostgreSQL schema for Foodly. It is derived from the
domain models in [03_Data_Models.md](03_Data_Models.md) and serves the API
described in [02_API_Design.md](02_API_Design.md).

---

## Conventions

- **Naming**: `snake_case` for all tables, columns, and constraints.
- **Primary keys**: `BIGINT GENERATED ALWAYS AS IDENTITY` (auto-increment, 64-bit). Referred to as `BIGINT` in FK columns.
- **Timestamps**: `TIMESTAMPTZ NOT NULL DEFAULT now()`. Always stored in UTC.
- **Soft deletes**: Not used. Deletes are hard deletes with `ON DELETE CASCADE` where appropriate.
- **Text**: `TEXT` (unbounded) unless a specific max length is enforced.
- **Arrays**: PostgreSQL native arrays (`TEXT[]`, `BIGINT[]`) are used sparingly, only for truly flat value lists that will never need per-element metadata (e.g. `recipe.notes`). Anything that may gain columns later gets its own table from the start.

---

## Extensions

```sql
CREATE EXTENSION IF NOT EXISTS "citext";   -- case-insensitive text (for email)
CREATE EXTENSION IF NOT EXISTS "pgcrypto"; -- gen_random_uuid() (kept for future use)
```

---

## Tables

### `users`

```sql
CREATE TABLE users (
    id              BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name            TEXT        NOT NULL,
    email           CITEXT      NOT NULL UNIQUE,
    password_hash   TEXT        NOT NULL,
    profile_picture TEXT,                          -- content hash; NULL = no picture
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    disabled_at     TIMESTAMPTZ                    -- 021: set while an admin disabled the account
);

CREATE INDEX idx_users_name_trgm ON users USING gin (name gin_trgm_ops);
CREATE INDEX idx_users_profile_picture ON users(profile_picture);  -- 017, orphan cleanup
```

> The trigram index on `name` powers the `GET /api/v1/users/search?q=...` endpoint (substring/prefix matching). Requires `CREATE EXTENSION IF NOT EXISTS "pg_trgm";`.

---

### `refresh_tokens`

```sql
CREATE TABLE refresh_tokens (
    id         BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id    BIGINT      NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_hash TEXT        NOT NULL UNIQUE,  -- hash of the refresh token (never store raw)
    expires_at TIMESTAMPTZ NOT NULL,              -- min(created_at + REFRESH_TOKEN_EXPIRY_DAYS, family_expires_at)
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    family_id  TEXT        NOT NULL,              -- one per login; rotations stay in the family (013)
    family_expires_at TIMESTAMPTZ NOT NULL,       -- login + 90 days, absolute
    used_at    TIMESTAMPTZ                        -- set on rotation; used rows kept for reuse detection
);

CREATE INDEX idx_refresh_tokens_user ON refresh_tokens(user_id);
CREATE INDEX idx_refresh_tokens_family ON refresh_tokens(family_id);
```

> Replaying a used token more than 10 s after its rotation deletes the whole family. Rows of expired
> families are removed on the user's next login.

> **Unused today:** `ws_tickets` is created by `001_users_and_auth.sql` and mapped in `schema.rs`, but no code path
> reads or writes it yet — it was sketched for short-lived WebSocket auth. Revisit when the WS layer lands.
> Expired/used tickets would be cleaned up by a background job.

---

### `tags`

```sql
CREATE TABLE tags (
    id   TEXT PRIMARY KEY,   -- name, or name~icon for a variant (e.g. 'Vegan~fluent:1f331', 031)
    name TEXT NOT NULL,      -- 031: what is shown and searched
    icon TEXT,               -- 031: icon ref (lucide:/tabler:/fluent:) or NULL
    CHECK (id = name || coalesce('~' || icon, ''))   -- 031
);
```

> Tags are free and global: every tag a recipe save created, in the canonical spelling
> (#714, see `02_API_Design.md`). `id = name` is a deliberate simplification — see Open Questions in 03_Data_Models.md
> for the renaming caveat.
>
> **029 (canonical spellings):** the SQL file only makes the `recipe_tags` foreign key `ON UPDATE CASCADE`. The renaming
> is a one-off in Rust right after the migrations (`canonicalize_tags` in `src/db/mod.rs`, claim `029_canonical_tags`),
> so it uses the same `canonical_tag_name` as recipe saves rather than SQL `lower()`/`upper()`, which follow the
> database's locale. Every tag without an icon gets its canonical spelling; tags that become the same tag (equal after
> normalizing, case ignored, e.g. `low  Carb` and `LOW CARB`) are merged as in 018: the curated one, else the smallest
> id wins, the losers' recipes move over with the smallest position per recipe (`bbq  sauce` + `BBQ sauce` →
> `Bbq sauce`). Should the new name already be held by another tag in the
> database's `lower()` (locales differ from Rust's lowercase), the tag is merged into that one instead of failing the
> start. Two curated tags that differ only in whitespace or a leading `#` are merged like this too; the
> loser's icon is dropped and logged.
>
> **031 (tag variants, Foodly-FE #763):** adds `name` and `icon`; existing rows get `name = id`, no icon, so every id
> stays (also legacy ids with `~`). The CHECK ties id, name and icon together; the unique index on `lower(id)` stays.
> A `BEFORE INSERT OR UPDATE` trigger derives `name`/`icon` from the id when a writer sets only the id (an insert
> without `name`, or a rename of `id` alone, e.g. 029): split at the first `~` if a valid ref follows, otherwise the
> whole id is the name. Recipe saves set all three columns.
>
> **030 (tag tokens, Foodly-FE #762):** no SQL file; a one-off in Rust after 029 (`rewrite_stored_tag_tokens` in
> `src/db/mod.rs`, claim `030_tag_tokens`). 029 renamed the tags but not the tokens `{Tag}`/`{!Tag}` in recipe texts,
> so these are rewritten to the existing ids with the same `rewrite_tag_tokens` that recipe saves use: `recipes.name`,
> `size_text`, `size_note`, each element of `notes`, `sections.name`, `steps.text`,
> `recipe_ingredients.text`/`amount`/`amount_prefix`/`unit`/`display_name` and `recipe_notes.text`. Changed rows
> bump the recipe's `sync_version` (025 triggers; for personal notes, which have no trigger, the step bumps it
> itself); `updated_at` of recipes and notes stays. The log names the number of changed rows per column.
>
> **032 (tag aliases, Foodly-FE #764):** the SQL file creates `tag_aliases` (below). The data part is a one-off in Rust
> after 030 (`migrate_legacy_tags` in `src/db/mod.rs`, claim `032_tag_aliases`), in one transaction:
> 1. Every tag with an operator SVG (a SHA-256 hash) and no icon becomes `Name~svg:<hash>` (name normalized:
>    whitespace, leading `#`). A tag whose name holds a `~` and already looks like a variant (normalized name, then a
>    creatable ref: `X~lucide:leaf`, which the FE shows as a variant anyway) keeps its id and gets `name`/`icon` set.
>    Any other `~` becomes `-` (`A~b` → `A-b`). Tags with an `svg` that is no hash keep their id (logged). Renames
>    cascade to `recipe_tags` (and bump the recipes' `sync_version` through its triggers); if the new id already exists
>    (case-insensitively) or is an alias of an earlier rename, the tag is merged into that tag as in 029. Each step is
>    logged.
> 2. Each old id of a renamed or merged tag goes into `tag_aliases`.
> 3. All tag tokens are rewritten as in 030, now with the aliases (`{Portionen}` → `{Portionen~svg:<hash>}`). The log
>    names the renamed tags and the changed rows per column.
>
> `TAG_MIGRATION_DRY_RUN=1` on a start runs and logs all of it, then rolls it back including the claim (dry run); the
> next start without it migrates. A step that is already claimed does nothing and logs
> nothing in a dry run; 040 below follows the same switch. The `tag-icon` CLI is gone: icons come with the variant.
>
> **040 (operator icons removed, Foodly-FE #969):** no SQL file; a one-off in Rust after 032 (`remove_svg_tags` in
> `src/db/mod.rs`, claim `040_remove_svg_tags`), in one transaction:
> 1. Every tag with an `svg:` icon becomes its name without an icon (`Portionen~svg:<hash>` → `Portionen`), or is merged
>    into the tag that already has this name (case-insensitively). Recipes keep the tag. Each step is logged.
> 2. The old id goes into `tag_aliases`; aliases that pointed to it follow, so 032's `portionen` now names `Portionen`.
> 3. All tag tokens are rewritten as in 032.
> 4. The column `tags.svg` (hash of the icon file) is dropped. The icon files stay on disk.
>
> 002 still creates `svg` on a new database, where 029 and 032 may read it before 040 drops it. 018 runs on every start and
> 029/032 run again when their claim is deleted, so all three read it as `to_jsonb(tags) ->> 'svg'`, which is NULL without
> the column. `TAG_MIGRATION_DRY_RUN=1` covers 040 as well, but if 032 is not done yet either, the log misses the variants
> 032 would create. Going back to an older version needs a backup.

### `tag_aliases`

```sql
CREATE TABLE tag_aliases (
    old_id_lower TEXT PRIMARY KEY,   -- old id as tag_token_key: normalized, lowercased in Rust
    new_id TEXT NOT NULL REFERENCES tags(id) ON DELETE RESTRICT ON UPDATE CASCADE
);
```

> Old ids of renamed tags (032, 040, later #696). Recipe saves replace a `tags` entry whose key is an alias by `new_id`
> before resolving it, and the token rewrite maps alias keys to `new_id` (an alias wins over a tag with the same key).
> A rename of the target follows by cascade; deleting a
> target is refused, so a merge moves its aliases first (`merge_tags`).

---

### `ingredients`

```sql
CREATE TABLE ingredients (
    id               BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name             TEXT NOT NULL,          -- singular; unique on lower(name)
    name_plural      TEXT,                   -- NULL = same as name
    weight_plural    BOOLEAN,                -- plural after g/ml amounts; NULL when name_plural is NULL
    category         TEXT NOT NULL DEFAULT 'sonstiges',  -- CHECK: fixed category list
    density_g_per_ml NUMERIC(5,3),
    piece_weight_g   NUMERIC(7,1),
    kcal_100g        NUMERIC(6,1),
    fat_100g         NUMERIC(5,1),
    carbs_100g       NUMERIC(5,1),
    sugar_100g       NUMERIC(5,1),
    protein_100g     NUMERIC(5,1),
    fiber_100g       NUMERIC(5,1),
    salt_100g        NUMERIC(5,2),
    nutrition_source TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),  -- set by trigger on UPDATE
    saturated_fat_100g NUMERIC(5,1)          -- 024; CHECK: >= 0 and <= fat_100g when both are set
);
CREATE UNIQUE INDEX ingredients_name_lower_key ON ingredients (lower(name));
```

> Global catalog, curated server-side through migrations (002 created it, 014 extended it, 015 loads the
> starter list from `resources/data/ingredients.json`, 022 adds aliases to existing databases, 024 adds and fills
> `saturated_fat_100g`, see `05_Ingredient_Catalog_Data.md`). Users cannot add entries.
> NULL always means "unknown", never 0. `ingredients_values_check` rejects blank names, `weight_plural` without a
> plural, non-positive density/piece weight and negative nutrition values.

### `ingredient_aliases`

```sql
CREATE TABLE ingredient_aliases (
    id            BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    ingredient_id BIGINT NOT NULL REFERENCES ingredients(id) ON DELETE CASCADE,
    alias         TEXT NOT NULL CHECK (btrim(alias) <> '')
);
CREATE UNIQUE INDEX ingredient_aliases_alias_lower_key ON ingredient_aliases (lower(alias));
CREATE INDEX idx_ingredient_aliases_ingredient ON ingredient_aliases (ingredient_id);
```

> An alias must not equal any ingredient `name` (case-insensitive). Triggers on both tables enforce it
> (`ingredients_reject_alias_as_name`, `ingredient_aliases_reject_name_as_alias`), serialized by an advisory lock on
> the lowercased word.

### `ingredient_unit_weights`

```sql
CREATE TABLE ingredient_unit_weights (
    ingredient_id BIGINT NOT NULL REFERENCES ingredients(id) ON DELETE CASCADE,
    unit          TEXT NOT NULL CHECK (unit <> ''),
    grams         NUMERIC(7,1) NOT NULL CHECK (grams > 0),
    PRIMARY KEY (ingredient_id, unit)
);
```

> A BEFORE trigger normalizes `unit` like the FE's `normalizeUnit` (trim, lowercase, one trailing dot removed), so
> `"Stück."` is stored as `"stück"`.

---

### `images`

```sql
CREATE TABLE images (
    id       BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    hash     TEXT NOT NULL UNIQUE,   -- content hash = filename on disk
    name     TEXT,                   -- optional display name
    owner_id BIGINT REFERENCES users(id),  -- uploader; NULL for legacy/system images
    size_bytes BIGINT NOT NULL DEFAULT 0,  -- for the per-user quota; 0 for images before 012
    uploaded_at TIMESTAMPTZ NOT NULL DEFAULT now()  -- last upload of these bytes (017)
);

CREATE INDEX idx_images_owner_id ON images(owner_id);
```

> The actual image binary lives on disk at `<storage_root>/<hash[0:2]>/<hash[2:4]>/<hash>`. `owner_id`
> records who uploaded the image so that only the owner may delete it.

**Orphan cleanup (Foodly-FE #554).** An image lives only while something references it: a recipe
(`recipes.main_image_id` or `recipe_images`) or a user's profile picture (`users.profile_picture`, a hash).
The server deletes every other image that was neither uploaded nor released within the grace period
(`IMAGE_ORPHAN_GRACE_HOURS`, default 24) — once at start, then hourly (`src/services/image_cleanup.rs`).
That covers editor uploads that were never saved (discarded edits, discarded copies, dropped offline
conflicts), images removed from a recipe and images of deleted recipes, unless a copy (`POST /recipes/:id/copy`,
`POST /recipes/from-public-link`) still references them. Each image goes in its own
transaction (row, and with it `image_uploaders` by cascade); the file is removed after the commit, under
the hash lock and only if no `images` row or profile picture uses the hash.
`uploaded_at` is refreshed by every upload of the bytes (re-uploading known bytes included). Triggers append
to `image_releases` whenever a `recipe_images` row is deleted (every save replaces the gallery, so each save
logs its gallery images; recipe deletes cascade), a recipe's main image changes or the recipe is deleted,
or a user's profile picture changes away from it, so the grace period also protects an edit
elsewhere (another device, the offline queue) that still holds an image just removed. Rows from before
migration 017 got the migration time as `uploaded_at`. Rows a running transaction holds (e.g. a recipe
save attaching them) are skipped until the next run. Each run logs the
number of images and files and the bytes freed. `IMAGE_CLEANUP=off` disables the job.

### `image_releases`

When a recipe or profile picture last dropped an image (017), written by triggers on `recipe_images`,
`recipes` and `users`. Append-only and without a foreign key on purpose, so recording a release never locks
`images` rows; the cleanup ignores and prunes entries older than the grace period.

```sql
CREATE TABLE image_releases (
    image_id    BIGINT      NOT NULL,
    released_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX idx_image_releases_image ON image_releases(image_id, released_at);
```

### `image_uploaders`

Everyone who uploaded an image's bytes (the owner included). Recipes may only reference images the user
owns or has uploaded, or that are already attached to the recipe.

```sql
CREATE TABLE image_uploaders (
    image_id BIGINT NOT NULL REFERENCES images(id) ON DELETE CASCADE,
    user_id  BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (image_id, user_id)
);
```

---

### `recipes`

```sql
CREATE TABLE recipes (
    id               BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner_id         BIGINT      NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name             TEXT        NOT NULL,
    source           TEXT,
    work_minutes     INT,
    overall_minutes  INT,
    size_number      NUMERIC(6,2) CHECK (size_number > 0), -- editable portion count (2.5); NULL = fixed descriptor (026)
    size_text        TEXT,                         -- TagText label (e.g. "{Portionen}")
    notes            TEXT[]      NOT NULL DEFAULT '{}',
    main_image_id    BIGINT      REFERENCES images(id) ON DELETE SET NULL,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    sync_version     BIGINT      NOT NULL DEFAULT 1,       -- 025, delta sync, maintained by triggers
    size_note        TEXT                                  -- TagText reference size or form, display only (026)
);

CREATE INDEX idx_recipes_owner ON recipes(owner_id);
CREATE INDEX idx_recipes_main_image ON recipes(main_image_id);  -- 017, orphan cleanup
```

> `updated_at` is bumped only on **content** changes (name, sections, ingredients, etc.) — not on permission/sharing changes.

> 039 (Foodly-FE #968) dropped `time_display` (free-text time) and `nutrition` (JSONB per serving). A non-blank time became
> the first note, `Zeit: <text>`. These recipes, and only these, got a new `sync_version` and `updated_at`, so an edit begun
> before gets `409 STALE_RECIPE` instead of overwriting the note. Stored nutrition values were discarded.
> 004 still creates `time_display` on a new database and 039 drops it in the same start. No later step may read either column,
> as every migration runs on every start. Older versions of the backend need the columns, so going back needs a backup.

> `sync_version` (025, Foodly-FE #624) grows with every change visible in `GET /recipes/:id` for any user, maintained
> only by triggers so no write path can forget it:
> - `recipes_bump_sync_version` (BEFORE UPDATE, row): any changed column, unless the statement already moves
>   `sync_version` itself.
> - Statement triggers with transition tables (`<table>_sync_version_ins/_upd/_del`, one bump per recipe and
>   statement) on `sections`, `recipe_tags`, `recipe_images`, `recipe_editors`, `recipe_viewers`, `recipe_groups`,
>   `user_ratings` (by `recipe_id`) and `steps`, `recipe_ingredients` (by `section_id` → `sections.recipe_id`).
> - `ingredients_bump_sync_version` / `images_bump_sync_version` (AFTER UPDATE, row): a real change of an
>   ingredient's `name` or an image's `name`/`hash` bumps the recipes that show it; the catalog upserts re-running
>   at every start change nothing.
> - For `categoryShare` (036): the same kind of statement triggers on `user_category_members`, `user_category_groups`,
>   `user_category_recipes` (only in shared categories, not for a changed `position`) and `group_members` (only the
>   recipes the person added to shared categories), plus BEFORE DELETE triggers on `user_categories` and `users`,
>   because a cascade is over before statement triggers fire.
>
> Not wired up on purpose: per-user tables outside the detail (`recipe_notes`, `recipe_comments`,
> `recipe_public_links`, `share_invites`). Joining a group otherwise changes `myRole`/`myAccessSince` only,
> which `GET /recipes/sync-state` reports per user. A table that later becomes part of the detail needs triggers too.

---

### `recipe_tags`

Junction table for the many-to-many relationship between recipes and tags. Preserves order.

```sql
CREATE TABLE recipe_tags (
    recipe_id  BIGINT NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    tag_id     TEXT   NOT NULL REFERENCES tags(id) ON DELETE CASCADE ON UPDATE CASCADE,  -- 029
    position   INT    NOT NULL DEFAULT 0,

    PRIMARY KEY (recipe_id, tag_id)
);
```

> Renaming a tag (029) carries its rows along; that is an UPDATE of `recipe_tags`, so the recipes' `sync_version`
> moves (025) and clients pick up the new name with the delta sync. `updated_at` stays.

---

### `recipe_images`

Gallery images for a recipe (excludes `main_image_id`). Preserves order.

```sql
CREATE TABLE recipe_images (
    recipe_id BIGINT NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    image_id  BIGINT NOT NULL REFERENCES images(id) ON DELETE CASCADE,
    position  INT    NOT NULL DEFAULT 0,

    PRIMARY KEY (recipe_id, image_id)
);

CREATE INDEX idx_recipe_images_image ON recipe_images(image_id);  -- 017, orphan cleanup
```

---

### `recipe_editors`

```sql
CREATE TABLE recipe_editors (
    recipe_id BIGINT NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    user_id   BIGINT NOT NULL REFERENCES users(id)   ON DELETE CASCADE,
    added_at  TIMESTAMPTZ NOT NULL DEFAULT now(),

    PRIMARY KEY (recipe_id, user_id)
);

CREATE INDEX idx_recipe_editors_user ON recipe_editors(user_id);
```

---

### `recipe_viewers`

```sql
CREATE TABLE recipe_viewers (
    recipe_id BIGINT NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    user_id   BIGINT NOT NULL REFERENCES users(id)   ON DELETE CASCADE,
    added_at  TIMESTAMPTZ NOT NULL DEFAULT now(),

    PRIMARY KEY (recipe_id, user_id)
);

CREATE INDEX idx_recipe_viewers_user ON recipe_viewers(user_id);
```

> The index on `user_id` is critical: the `GET /api/v1/recipes` endpoint queries "all recipes where user is owner OR editor OR viewer", which requires efficient lookup by user across all three roles.

> `added_at` records when the user was added as editor/viewer. It powers the recipe's `myAccessSince` field (owner → `recipes.created_at`) and the optional `sort.field = "accessSince"`.

---

### `sections`

```sql
CREATE TABLE sections (
    id        BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    recipe_id BIGINT NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    name      TEXT,
    position  INT    NOT NULL DEFAULT 0
);

CREATE INDEX idx_sections_recipe ON sections(recipe_id);
```

---

### `steps`

Instruction steps within a section. Stored as their own rows so that per-step metadata (e.g. `duration` for recipe-linked timers) can be added later with a simple `ALTER TABLE ADD COLUMN` — no data migration required.

```sql
CREATE TABLE steps (
    id         BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    section_id BIGINT NOT NULL REFERENCES sections(id) ON DELETE CASCADE,
    text       TEXT   NOT NULL,          -- the instruction text
    position   INT    NOT NULL DEFAULT 0
    -- future: duration INT  (seconds, for recipe-linked timers)
);

CREATE INDEX idx_steps_section ON steps(section_id);
```

---

### `recipe_ingredients`

```sql
CREATE TABLE recipe_ingredients (
    id            BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    section_id    BIGINT NOT NULL REFERENCES sections(id) ON DELETE CASCADE,
    ingredient_id BIGINT REFERENCES ingredients(id) ON DELETE SET NULL,  -- NULL = freetext line
    text          TEXT,               -- suffix after ingredient name, OR standalone freetext
    amount        TEXT,               -- quantity as string (e.g. "500", "2-3")
    amount_prefix TEXT,               -- prefix before amount (e.g. "ca.")
    unit          TEXT,               -- unit string (e.g. "g", "EL")
    position      INT    NOT NULL DEFAULT 0,
    display_name  TEXT,               -- 023: alias the line was entered with, NULL = catalog name
    CONSTRAINT recipe_ingredients_display_name_check
        CHECK (display_name IS NULL OR ingredient_id IS NOT NULL)
);

CREATE INDEX idx_recipe_ingredients_section ON recipe_ingredients(section_id);
CREATE INDEX idx_recipe_ingredients_ingredient ON recipe_ingredients(ingredient_id);  -- 023
```

> `ingredient_id` uses `ON DELETE SET NULL`: if a catalog ingredient is ever
> removed, the recipe line degrades to freetext rather than being deleted.
>
> `display_name` (023, Foodly-FE #607) is always an alias of the linked entry in the catalog's spelling; the API checks
> it on write. Two triggers keep it that way: `recipe_ingredients_clear_display_name` clears it whenever
> `ingredient_id` changes (including the `SET NULL` above), and `ingredient_aliases_clear_display_names` clears it when
> its alias is deleted, renamed or moved (a change of case only takes the new spelling).

---

### `user_ratings`

```sql
CREATE TABLE user_ratings (
    recipe_id BIGINT NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    user_id   BIGINT NOT NULL REFERENCES users(id)   ON DELETE CASCADE,
    -- Rating in quarters: 4 = 1.00 … 17 = 4.25 … 20 = 5.00 (migration 016).
    rating_quarters SMALLINT NOT NULL CHECK (rating_quarters BETWEEN 4 AND 20),

    PRIMARY KEY (recipe_id, user_id)
);
```

> Ratings are embedded in the recipe response as `recipe.rating[]`. This table is
> never directly exposed via the API as a standalone resource.

---

### `recipe_notes`

```sql
CREATE TABLE recipe_notes (
    recipe_id  BIGINT      NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    user_id    BIGINT      NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    text       TEXT        NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (recipe_id, user_id)
);
```

> One private note per user and recipe. An empty note is deleted, not stored.

---

### `recipe_comments`

```sql
CREATE TABLE recipe_comments (
    id         BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    recipe_id  BIGINT      NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    user_id    BIGINT      NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    text       TEXT        NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX recipe_comments_recipe_created_idx ON recipe_comments (recipe_id, created_at, id);
```

---

### `user_categories`

```sql
CREATE TABLE user_categories (
    id          BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id     BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name        TEXT   NOT NULL,
    sort_order  INT,                         -- position among the user's categories
    color       TEXT   NOT NULL,             -- primary hex color (e.g. "#e11d48")
    color_light TEXT,                        -- optional light-mode override
    color_dark  TEXT                         -- optional dark-mode override
);

CREATE INDEX idx_user_categories_user ON user_categories(user_id);
```

---

### `user_category_recipes`

Ordered assignment of recipes to a user's category.

```sql
CREATE TABLE user_category_recipes (
    category_id BIGINT NOT NULL REFERENCES user_categories(id) ON DELETE CASCADE,
    recipe_id   BIGINT NOT NULL REFERENCES recipes(id)         ON DELETE CASCADE,
    position    INT    NOT NULL DEFAULT 0,
    added_by    BIGINT NOT NULL REFERENCES users(id)           ON DELETE CASCADE,  -- 036
    added_at    TIMESTAMPTZ NOT NULL DEFAULT now(),                                -- 036

    PRIMARY KEY (category_id, recipe_id)
);

CREATE INDEX idx_user_category_recipes_recipe   ON user_category_recipes(recipe_id);
CREATE INDEX idx_user_category_recipes_added_by ON user_category_recipes(added_by);
```

> `added_by` caps what a shared category passes on (view `category_active_recipes`). Rows from before 036 belong to the
> category's owner, as does a row written without it (trigger `user_category_recipes_default_added_by`, for a backend
> rolled back to before 036).

---

### `user_category_members`, `user_category_groups`

Categories shared with people and with groups (Foodly-FE #870, migration 036): one role each.

```sql
CREATE TABLE user_category_members (
    category_id BIGINT      NOT NULL REFERENCES user_categories(id) ON DELETE CASCADE,
    user_id     BIGINT      NOT NULL REFERENCES users(id)           ON DELETE CASCADE,
    role        TEXT        NOT NULL CHECK (role IN ('editor', 'viewer')),
    added_at    TIMESTAMPTZ NOT NULL DEFAULT now(),

    PRIMARY KEY (category_id, user_id)
);

CREATE INDEX idx_user_category_members_user ON user_category_members(user_id);

-- user_category_groups: the same with `group_id` instead of `user_id`
CREATE INDEX idx_user_category_groups_group ON user_category_groups(group_id);
```

---

### `user_category_positions`

Where a person sorted a category that is shared with them (Foodly-FE #871). Without a row it comes last. The owner's
position is `user_categories.sort_order`; a transfer swaps the two. The row stays when the person leaves the category.

```sql
CREATE TABLE user_category_positions (
    user_id     BIGINT NOT NULL REFERENCES users(id)           ON DELETE CASCADE,
    category_id BIGINT NOT NULL REFERENCES user_categories(id) ON DELETE CASCADE,
    sort_order  INT    NOT NULL,

    PRIMARY KEY (user_id, category_id)
);

CREATE INDEX idx_user_category_positions_category ON user_category_positions(category_id);
```

---

### `groups`

```sql
CREATE TABLE groups (
    id       BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name     TEXT   NOT NULL,
    owner_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE
);

CREATE INDEX idx_groups_owner ON groups(owner_id);
```

---

### `group_members`

```sql
CREATE TABLE group_members (
    group_id BIGINT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    user_id  BIGINT NOT NULL REFERENCES users(id)  ON DELETE CASCADE,
    added_at TIMESTAMPTZ NOT NULL DEFAULT now(),  -- migration 019

    PRIMARY KEY (group_id, user_id)
);

CREATE INDEX idx_group_members_user ON group_members(user_id);
```

> The index on `user_id` supports `GET /api/v1/groups` (list groups where user
> is owner **or** member). `added_at` dates a member's access through the
> group's recipe shares; `PUT /groups/:id` keeps it for members who stay.

---

### `recipe_groups`

Recipes shared with groups (Foodly-FE #598, migration 019): one role per group.

```sql
CREATE TABLE recipe_groups (
    recipe_id BIGINT      NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    group_id  BIGINT      NOT NULL REFERENCES groups(id)  ON DELETE CASCADE,
    role      TEXT        NOT NULL CHECK (role IN ('editor', 'viewer')),
    added_at  TIMESTAMPTZ NOT NULL DEFAULT now(),

    PRIMARY KEY (recipe_id, group_id)
);

CREATE INDEX idx_recipe_groups_group ON recipe_groups(group_id);
```

---

### `recipe_public_links`

Public read-only links to a recipe (Foodly-FE #515, migration 020). The token is stored in clear so active links can
be copied again. A link is active while `revoked_at` is null and `expires_at` is null or in the future.
`created_by` becomes null when that user is deleted; the link stays.

```sql
CREATE TABLE recipe_public_links (
    id         BIGSERIAL   PRIMARY KEY,
    recipe_id  BIGINT      NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    token      TEXT        NOT NULL UNIQUE,
    created_by BIGINT      REFERENCES users(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ,
    revoked_at TIMESTAMPTZ
);

CREATE INDEX idx_recipe_public_links_recipe ON recipe_public_links(recipe_id);
```

---

### `category_public_links`

Public read-only links to a category (Foodly-FE #872, migration 037): like `recipe_public_links`, with `category_id`
(`REFERENCES user_categories(id) ON DELETE CASCADE`) instead of `recipe_id`.

---

### `share_invites`

Invite links (Foodly-FE #868, migration 033): accepting one gives `role`. Token, `created_by`, expiry and revocation as
in `recipe_public_links`. Exactly one of `recipe_id` and `category_id` is set (categories: Foodly-FE #872).

```sql
CREATE TABLE share_invites (
    id          BIGSERIAL   PRIMARY KEY,
    recipe_id   BIGINT      REFERENCES recipes(id)         ON DELETE CASCADE,
    category_id BIGINT      REFERENCES user_categories(id) ON DELETE CASCADE,
    role        TEXT        NOT NULL CHECK (role IN ('editor', 'viewer')),
    token       TEXT        NOT NULL UNIQUE,
    created_by  BIGINT      REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ,
    revoked_at  TIMESTAMPTZ,
    max_uses    INT         CHECK (max_uses BETWEEN 1 AND 100),

    CHECK (num_nonnulls(recipe_id, category_id) = 1)
);

CREATE INDEX idx_share_invites_recipe   ON share_invites(recipe_id);
CREATE INDEX idx_share_invites_category ON share_invites(category_id);
```

### `share_invite_uses`

Who redeemed an invite; `uses` is the number of rows. A row stays when the person leaves or is removed, so the same link
does not let them back in. It goes with the account, which frees one use of a limited invite.

```sql
CREATE TABLE share_invite_uses (
    invite_id   BIGINT      NOT NULL REFERENCES share_invites(id) ON DELETE CASCADE,
    user_id     BIGINT      NOT NULL REFERENCES users(id)         ON DELETE CASCADE,
    accepted_at TIMESTAMPTZ NOT NULL DEFAULT now(),

    PRIMARY KEY (invite_id, user_id)
);

CREATE INDEX idx_share_invite_uses_user ON share_invite_uses(user_id);
```

---

### `meal_plan_entries`

The planner (Foodly-FE #658, migration 027). `date` is the user's calendar day, hence `DATE` without time zone.
`position` is not unique: concurrent appends may share a value and are ordered by `id`. `servings` is read as
`float8` like `recipes.size_number`.

```sql
CREATE TABLE meal_plan_entries (
    id          BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id     BIGINT REFERENCES users(id) ON DELETE CASCADE,     -- personal plan
    group_id    BIGINT REFERENCES groups(id) ON DELETE CASCADE,    -- group plan
    date        DATE        NOT NULL,
    slot_id     BIGINT REFERENCES meal_slots(id) ON DELETE SET NULL, -- 038; NULL = no slot
    meal        TEXT        NOT NULL,                              -- breakfast | lunch | dinner, for old apps
    position    INT         NOT NULL,
    recipe_id   BIGINT REFERENCES recipes(id) ON DELETE CASCADE,
    text        TEXT,                                              -- free text, 1–120 characters
    servings    NUMERIC(6,2),
    created_by  BIGINT REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (num_nonnulls(user_id, group_id) = 1),
    CHECK (num_nonnulls(recipe_id, text) = 1),
    CHECK (meal IN ('breakfast', 'lunch', 'dinner')),
    CHECK (text IS NULL OR char_length(text) BETWEEN 1 AND 120),
    CHECK (servings > 0)
);

CREATE INDEX idx_meal_plan_entries_user_date  ON meal_plan_entries(user_id, date)  WHERE user_id IS NOT NULL;
CREATE INDEX idx_meal_plan_entries_group_date ON meal_plan_entries(group_id, date) WHERE group_id IS NOT NULL;
CREATE INDEX idx_meal_plan_entries_recipe     ON meal_plan_entries(recipe_id);  -- cascade on recipe delete
CREATE INDEX idx_meal_plan_entries_slot       ON meal_plan_entries(slot_id);
```

### `meal_slots`

The slots of each plan (Foodly-FE #841, migration 038). The code checks that an entry's slot is one of its own plan and
that a name is unique per plan without regard to case. The view `default_meal_slots` holds the three standard slots;
registration and group creation copy it, and the migration does so for plans without any slot. A plan's last slot cannot
be deleted, so those are the plans from before the slots, and a second start changes nothing.

```sql
CREATE TABLE meal_slots (
    id               BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id          BIGINT REFERENCES users(id) ON DELETE CASCADE,     -- personal plan
    group_id         BIGINT REFERENCES groups(id) ON DELETE CASCADE,    -- group plan
    name             TEXT        NOT NULL,                              -- trimmed, 1–30 characters
    icon             TEXT        NOT NULL,
    color            TEXT        NOT NULL,                              -- #rrggbb
    position         INT         NOT NULL,
    time             TEXT,                                              -- HH:MM
    default_servings NUMERIC(6,2),
    standard_meal    TEXT,                                              -- breakfast | lunch | dinner, for old apps
    CHECK (num_nonnulls(user_id, group_id) = 1),
    CHECK (char_length(name) BETWEEN 1 AND 30),
    CHECK (color ~ '^#[0-9a-f]{6}$'),
    CHECK (time ~ '^([01][0-9]|2[0-3]):[0-5][0-9]$'),
    CHECK (default_servings > 0),
    CHECK (standard_meal IN ('breakfast', 'lunch', 'dinner')),
    UNIQUE (user_id, standard_meal),
    UNIQUE (group_id, standard_meal)
);

CREATE INDEX idx_meal_slots_user  ON meal_slots(user_id)  WHERE user_id IS NOT NULL;
CREATE INDEX idx_meal_slots_group ON meal_slots(group_id) WHERE group_id IS NOT NULL;
```

---

### `shopping_lists`, `shopping_list_items`, `shopping_list_item_sources`, `shopping_list_item_categories`

Shopping lists (Foodly-FE #659, migration 028). `version` is the list's ETag; statement triggers on items and sources
(one bump per list and statement), a row trigger on the list (name, category order) and one on `recipes.name` keep it current, so
cascades from outside count too. `amount` is read as `float8` like `recipes.size_number`. The item category check
repeats the list of `ingredients_category_check` (014) and is re-added on every start like it; so do the one of
`shopping_list_item_categories` (034) and `CATEGORIES` in `src/models/shopping.rs`, a test compares all four.

Migration 034 (Foodly-FE #856) adds the list's category order and the categories it remembers per ingredient. The
latter outlive the items; free text is keyed by its name lower-cased in Rust, independent of the database's locale. A
trigger on `ingredients.category` bumps the lists with that ingredient (their `defaultCategory` changes).

Migration 035 (Foodly-FE #886) adds what each source contributes and `manual`. A share has six decimals, three more
than an item: 0.3333 kg takes the 333.3 g off again that it added, not 333 g. `manual` is filled once, when the column is created
(`true` for items without sources).

```sql
CREATE TABLE shopping_lists (
    id          BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id     BIGINT REFERENCES users(id) ON DELETE CASCADE,     -- personal list
    group_id    BIGINT REFERENCES groups(id) ON DELETE CASCADE,    -- group list
    name        TEXT        NOT NULL,                              -- trimmed, 1–60 characters
    version     BIGINT      NOT NULL DEFAULT 1,
    created_by  BIGINT REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    category_order TEXT[],                                         -- NULL = catalog order; completed on read
    CHECK (num_nonnulls(user_id, group_id) = 1)
);

CREATE TABLE shopping_list_items (
    id             BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    list_id        BIGINT      NOT NULL REFERENCES shopping_lists(id) ON DELETE CASCADE,
    position       INT         NOT NULL,
    name           TEXT        NOT NULL,                           -- 1–200 characters
    ingredient_id  BIGINT REFERENCES ingredients(id) ON DELETE SET NULL,
    category       TEXT        NOT NULL DEFAULT 'sonstiges',       -- catalog category list (014)
    amount         NUMERIC(12,3) CHECK (amount > 0),
    unit           TEXT,
    note           TEXT,
    checked        BOOLEAN     NOT NULL DEFAULT false,
    checked_by     BIGINT REFERENCES users(id) ON DELETE SET NULL,
    checked_at     TIMESTAMPTZ,
    created_by     BIGINT REFERENCES users(id) ON DELETE SET NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    manual         BOOLEAN     NOT NULL DEFAULT false              -- something without a recipe went into it
);

CREATE TABLE shopping_list_item_sources (
    item_id             BIGINT NOT NULL REFERENCES shopping_list_items(id) ON DELETE CASCADE,
    recipe_id           BIGINT NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
    meal_plan_entry_id  BIGINT REFERENCES meal_plan_entries(id) ON DELETE SET NULL,
    amount              NUMERIC(15,6) CHECK (amount > 0),      -- as sent; NULL = without or unknown
    unit                TEXT,
    UNIQUE (item_id, recipe_id, meal_plan_entry_id)   -- NULLs distinct: deleting a plan entry never fails
);

CREATE TABLE shopping_list_item_categories (          -- only categories other than the default
    id             BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    list_id        BIGINT NOT NULL REFERENCES shopping_lists(id) ON DELETE CASCADE,
    ingredient_id  BIGINT REFERENCES ingredients(id) ON DELETE CASCADE,
    name_key       TEXT,                              -- free text, lower-cased
    category       TEXT   NOT NULL,                   -- catalog category list (014)
    CHECK (num_nonnulls(ingredient_id, name_key) = 1),
    UNIQUE NULLS NOT DISTINCT (list_id, ingredient_id, name_key)
);
```

Indexes: lists by `user_id`/`group_id`, items by `(list_id, position)` and `ingredient_id`, sources by `recipe_id`
and `meal_plan_entry_id`.

---

### Views `recipe_base_access`, `recipe_access`

`recipe_access` is the single source of a user's effective role on a recipe: one row per `(recipe_id, user_id)` with
`role` (`owner` > `editor` > `viewer`, highest path wins) and `since` (earliest access over all paths). Every access
check, `GET /recipes`, `POST /recipes/search` (visibility, `accessRights`, `accessSince`) and the category
assignment check read this view. Only adding to someone else's category asks `recipe_base_access` instead (#884).

- `recipe_base_access` (019) has the paths without categories: the owner (`recipes.created_at`),
  `recipe_editors`/`recipe_viewers` (`added_at`) and, for every `recipe_groups` row, the group owner (share `added_at`)
  and each member (later of share and membership `added_at`).
- `recipe_access` (036) adds shared categories: every person in the category gets the weaker of their role there and the
  **base** role of the person who added the recipe, since the latest of the share, joining the group and `added_at` of
  the recipe. Only base roles count, so there are no chains and no circles.

019 creates only `recipe_base_access`: if it re-created `recipe_access` on every start, access through categories would
be missing until 036 has run.

### Views on categories (036)

- `category_active_recipes`: the rows of `user_category_recipes` that count, with `rank`, the role the category can pass
  on. A row counts while `added_by` is the category's owner or takes part in it and has a base role. What the owner added
  without a base role stays theirs, with `rank` `NULL`. The base role is looked up per row (`LATERAL` with
  `OFFSET 0`), so one person or one recipe never evaluates the whole `recipe_base_access`.
- `category_access`: a user's role on a category (`owner`, `editor`, `viewer`).
- `recipe_category_shares`: every share of a recipe through a category, with the role it passes on (`categoryShare`,
  filters `shareStates` and `group`).

---

## Entity-Relationship Diagram

```mermaid
erDiagram
    users {
        bigint id PK
        text name
        citext email UK
        text password_hash
        text profile_picture
        timestamptz created_at
    }

    recipes {
        bigint id PK
        bigint owner_id FK
        text name
        text source
        int work_minutes
        int overall_minutes
        numeric size_number
        text size_text
        text size_note
        text[] notes
        bigint main_image_id FK
        timestamptz created_at
        timestamptz updated_at
        bigint sync_version
    }

    sections {
        bigint id PK
        bigint recipe_id FK
        text name
        int position
    }

    steps {
        bigint id PK
        bigint section_id FK
        text text
        int position
    }

    recipe_ingredients {
        bigint id PK
        bigint section_id FK
        bigint ingredient_id FK
        text text
        text amount
        text amount_prefix
        text unit
        int position
    }

    ingredients {
        bigint id PK
        text name UK
        text name_plural
        boolean weight_plural
        text category
        numeric density_g_per_ml
        numeric piece_weight_g
        numeric kcal_100g
        text nutrition_source
    }

    ingredient_aliases {
        bigint id PK
        bigint ingredient_id FK
        text alias UK
    }

    ingredient_unit_weights {
        bigint ingredient_id PK,FK
        text unit PK
        numeric grams
    }

    tags {
        text id PK
    }

    tag_aliases {
        text old_id_lower PK
        text new_id FK
    }

    images {
        bigint id PK
        text hash UK
        text name
        bigint owner_id FK
        bigint size_bytes
        timestamptz uploaded_at
    }

    recipe_editors {
        bigint recipe_id PK_FK
        bigint user_id PK_FK
        timestamptz added_at
    }

    recipe_viewers {
        bigint recipe_id PK_FK
        bigint user_id PK_FK
        timestamptz added_at
    }

    user_ratings {
        bigint recipe_id PK_FK
        bigint user_id PK_FK
        smallint rating_quarters
    }

    user_categories {
        bigint id PK
        bigint user_id FK
        text name
        int sort_order
        text color
        text color_light
        text color_dark
    }

    groups {
        bigint id PK
        text name
        bigint owner_id FK
    }

    recipe_groups {
        bigint recipe_id PK_FK
        bigint group_id PK_FK
        text role
        timestamptz added_at
    }

    users ||--o{ recipes : "owns"
    users ||--o{ user_categories : "has"
    users ||--o{ groups : "owns"
    users }o--o{ groups : "member of (group_members)"
    users |o--o{ meal_plan_entries : "personal plan"
    groups |o--o{ meal_plan_entries : "group plan"
    recipes |o--o{ meal_plan_entries : "planned"
    users |o--o{ meal_slots : "personal plan"
    groups |o--o{ meal_slots : "group plan"
    meal_slots |o--o{ meal_plan_entries : "stands in"
    users |o--o{ shopping_lists : "personal list"
    groups |o--o{ shopping_lists : "group list"
    shopping_lists ||--o{ shopping_list_items : "contains"
    shopping_lists ||--o{ shopping_list_item_categories : "remembers"
    shopping_list_items }o--o{ recipes : "for (shopping_list_item_sources)"

    recipes ||--o{ sections : "contains"
    recipes }o--o{ tags : "tagged (recipe_tags)"
    tag_aliases }o--|| tags : "renamed to"
    recipes }o--o{ images : "gallery (recipe_images)"
    recipes }o--o{ users : "editors (recipe_editors)"
    recipes }o--o{ users : "viewers (recipe_viewers)"
    recipes }o--o{ groups : "shared with (recipe_groups)"
    recipes |o--|| images : "main_image"

    sections ||--o{ steps : "contains"
    sections ||--o{ recipe_ingredients : "contains"
    ingredients ||--o{ ingredient_aliases : "known as"
    ingredients ||--o{ ingredient_unit_weights : "weighs"
    recipe_ingredients |o--o| ingredients : "references"

    user_ratings }o--|| recipes : "rates"
    user_ratings }o--|| users : "by"

    user_categories }o--o{ recipes : "contains (user_category_recipes)"
    user_categories }o--o{ users : "shared with (user_category_members)"
    user_categories }o--o{ groups : "shared with (user_category_groups)"
```

> Pure key-pair junctions (`recipe_tags`, `recipe_images`, `user_category_recipes`, `group_members`) are drawn as
> edges only. `recipe_editors` / `recipe_viewers` get their own blocks because they carry `added_at`, which powers
> `myAccessSince`.

---

## Key Queries & Index Rationale

### "List all recipes accessible to a user"

The most important query. Needs to UNION across three access paths:

```sql
SELECT r.* FROM recipes r WHERE r.owner_id = $1
UNION
SELECT r.* FROM recipes r JOIN recipe_editors re ON r.id = re.recipe_id WHERE re.user_id = $1
UNION
SELECT r.* FROM recipes r JOIN recipe_viewers rv ON r.id = rv.recipe_id WHERE rv.user_id = $1
ORDER BY ...
LIMIT $2;
```

**Indexes used:** `idx_recipes_owner`, `idx_recipe_editors_user`, `idx_recipe_viewers_user`.

### "Search users by name"

```sql
SELECT id, name, profile_picture
FROM users
WHERE id != $1                     -- exclude self
  AND name ILIKE '%' || $2 || '%'  -- or use similarity() with pg_trgm
LIMIT $3;
```

**Index used:** `idx_users_name_trgm` (GIN trigram index for efficient substring search).

### "List groups where user is owner or member"

```sql
SELECT g.* FROM groups g WHERE g.owner_id = $1
UNION
SELECT g.* FROM groups g JOIN group_members gm ON g.id = gm.group_id WHERE gm.user_id = $1;
```

**Indexes used:** `idx_groups_owner`, `idx_group_members_user`.

---

## Migration Strategy

Migrations are stored in `src/db/migrations/` as sequentially numbered `.sql` files and are applied **at startup** by the backend: `db::init_pool()` connects, then executes every file in order via `AsyncConnection::batch_execute`. Each schema migration is guarded with `IF NOT EXISTS`, so re-running on an already-migrated database is a no-op:

```
src/db/migrations/
├── 001_users_and_auth.sql        -- extensions (citext, pgcrypto, pg_trgm), users, refresh_tokens, ws_tickets
├── 002_catalog.sql               -- tags, ingredients
├── 003_images.sql                -- images (+ idx_images_owner_id)
├── 004_recipes.sql               -- recipes, recipe_tags, recipe_images, sections, steps,
│                                 -- recipe_ingredients, recipe_editors, recipe_viewers, user_ratings
├── 005_user_organizations.sql    -- user_categories, user_category_recipes, groups, group_members
├── 006_add_access_since.sql      -- ALTER: added_at on recipe_editors / recipe_viewers (upgrade path)
├── 007_invite_codes.sql          -- invite_codes
├── 008_default_favorites.sql     -- data_migrations; one-off: "Favoriten" for users without categories
│   …                           -- (009, recipes.nutrition, was removed with 039)
├── 014_ingredient_catalog.sql    -- ALTER ingredients (plural, category, …), ingredient_aliases, ingredient_unit_weights
├── 015_ingredient_starter_list.sql -- generated starter list of catalog ingredients
├── 016_rating_quarters.sql       -- user_ratings.rating (1–5) → rating_quarters (4–20), values × 4, once
├── 017_image_orphan_grace.sql    -- images.uploaded_at, image_releases + release triggers, indexes for the orphan cleanup
│   …
├── 022_ingredient_aliases.sql    -- one-off: more catalog aliases and Frühlingszwiebel "Stange" for databases from before #612
├── 023_recipe_ingredient_display_name.sql -- recipe_ingredients.display_name + check, index on ingredient_id, clearing triggers
├── 024_ingredient_saturated_fat.sql -- generated: ingredients.saturated_fat_100g + check, one-off fill from ingredients.json
├── 025_recipe_sync_version.sql   -- recipes.sync_version + bump triggers on recipes, its child tables, ingredients.name, images.name
├── 026_recipe_size_decimal.sql    -- recipes.size_number INT → NUMERIC(6,2) + check > 0 (once), recipes.size_note
├── 027_meal_plan.sql             -- meal_plan_entries (personal and group plans) + checks and indexes
├── 028_shopping_lists.sql        -- shopping_lists, items, sources + version triggers
├── 029_canonical_tags.sql        -- recipe_tags FK ON UPDATE CASCADE; tag renaming as a one-off in Rust (#714)
├── 031_tag_variants.sql          -- tags.name, tags.icon + CHECK, trigger deriving them from the id (#763; 030 is Rust only)
├── 032_tag_aliases.sql           -- tag_aliases; legacy tags to variants and token rewrite as a one-off in Rust (#764)
├── 033_share_invites.sql         -- share_invites, share_invite_uses (#868)
├── 034_shopping_list_categories.sql -- shopping_lists.category_order, shopping_list_item_categories + trigger on ingredients.category (#856)
├── 035_shopping_list_shares.sql  -- shopping_list_item_sources.amount/unit, shopping_list_items.manual filled once (#886)
├── 036_shared_categories.sql     -- user_category_members/_groups/_positions, user_category_recipes.added_by/added_at, recipe_access with categories (#870)
├── 037_category_public_links.sql -- category_public_links (#872)
├── 038_meal_slots.sql            -- meal_slots, default_meal_slots, meal_plan_entries.slot_id (#841)
├── 039_drop_recipe_time_nutrition.sql -- recipes.time_display → first note, then drops it and recipes.nutrition (#968)
└── (040, tags.svg, is Rust only: remove_svg_tags in src/db/mod.rs, #969)
```

CHECK constraints that may change later (e.g. the ingredient category list in 014) are dropped and re-added on every
start instead of being guarded, so editing the list in the file is enough. Each file runs as one implicit transaction,
so the table is never without the check.

**One-off data migrations** can't rely on `IF NOT EXISTS`: a `WHERE NOT EXISTS` insert would re-apply on every
restart after a user undid it. They claim a row in `data_migrations (name TEXT PRIMARY KEY, applied_at TIMESTAMPTZ)`
in the same statement and only act when the claim inserted it (see `008_default_favorites.sql`). A row there means
"done"; deleting it makes that migration run once more on the next start.

`006_add_access_since.sql` exists purely as an idempotent upgrade for databases created before `added_at` was folded into `004_recipes.sql`; on a fresh database both produce the same schema.
