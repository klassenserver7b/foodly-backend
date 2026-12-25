# 03 - Data Models & Storage

## Storage Policies

1. **Image Storage**: Images are stored locally on the server's disk. The database stores only the file hash (which acts
   as the filename). Files are stored in a nested folder structure (e.g., `images/ab/cd/abcdef...`) to avoid directory
   overload. Since images are content-addressed, they are immutable — the same hash always yields the same file.

2. **Pagination & Previews**: List endpoints (like `GET /api/v1/recipes`) use **offset-based** pagination via the
   `page` / `limit` query parameters (`page` defaults to 1, `limit` to 20, capped at 100; the SQL offset is
   `(page - 1) * limit`). Responses are wrapped as `{ "data": [...], "cursor": "2" | null }`, where `cursor` carries the
   **next page number** as a string (the field name the frontend already consumes) and is `null` on the last page —
   despite the name, nothing is cursor-encoded. The recipes list endpoint returns only preview data (no sections,
   ingredients, or steps), requiring a fetch to `GET /api/v1/recipes/:id` for full details. Small bounded catalogs
   (tags, ingredients) are unpaginated, but still wrapped in the usual envelope: `{ "data": [...] }`
   (`CatalogResponse<T>`), not a bare top-level array. Recipe list/search responses add `"total"`: the number of
   matches across all pages with the same filters.

3. **Timestamps**: All entities that support creation/update tracking use ISO 8601 UTC strings. `updatedAt` on recipes
   reflects content changes only — not permission/sharing changes. It is the version token for optimistic
   concurrency: `PUT /recipes/:id` accepts it back as `baseUpdatedAt` and answers `409 STALE_RECIPE` if the
   recipe changed since (no extra column; see `02_API_Design.md`).

---

## Domain Models

### User

| Field            | Type           | Notes                                                                    |
|------------------|----------------|--------------------------------------------------------------------------|
| `id`             | `UserId` (int) | Server-assigned, auto-increment.                                         |
| `name`           | `string`       | Display name. Unique is **not** enforced (users are identified by `id`). |
| `email`          | `string`       | Unique. Used for login.                                                  |
| `profilePicture` | `Hash \| null` | Content hash of the profile image; `null` if none set.                   |
| `passwordHash`   | `string`       | *(DB-only, never exposed via API.)* argon2id; changed via `POST /auth/password`. |
| `createdAt`      | `timestamp`    | Account creation date.                                                   |
| `disabledAt`     | `timestamp \| null` | Set while an admin has disabled the account (no login, no refresh, tokens rejected). Shown in the admin API only. |
| `isAdmin`        | `boolean`      | *(Derived, `GET /users/me` and admin API only.)* Current email is in `ADMIN_EMAILS`. |

### Recipe

| Field            | Type              | Notes                                                                           |
|------------------|-------------------|---------------------------------------------------------------------------------|
| `id`             | `RecipeId` (int)  | Server-assigned.                                                                |
| `owner`          | `UserId`          | Single owner. Drives "my recipes" in the frontend.                              |
| `editors`        | `UserId[]`        | Users who can edit. Any viewer/editor/owner can create a personal copy.         |
| `viewers`        | `UserId[]`        | Users who can view.                                                             |
| `editorGroups`   | `GroupId[]`       | Groups whose current people can edit (Foodly-FE #598).                          |
| `viewerGroups`   | `GroupId[]`       | Groups whose current people can view.                                           |
| `myRole`         | `'owner' \| 'editor' \| 'viewer'` | The requesting user's effective role (highest over all access paths). |
| `categoryShare`  | `'editor' \| 'viewer' \| null` | Highest role shared categories pass on for the recipe, to anyone (Foodly-FE #870). |
| `name`           | `string`          | Recipe title. May contain `{tagId}` tokens for inline tag rendering.            |
| `tags`           | `TagId[]`         | Array of tag IDs (= tag names).                                                 |
| `source`         | `string \| null`  | URL or freetext source attribution.                                             |
| `rating`         | `{ user: UserId, rating: number }[]` | Every user's rating (1.00–5.00 in 0.25 steps), ordered by user id; in previews and full responses. |
| `time`           | `string \| null`  | Human-readable time string (may contain `{tagId}` tokens).                      |
| `workMinutes`    | `int \| null`     | Active working time in minutes (for filtering).                                 |
| `overallMinutes` | `int \| null`     | Total time including waiting (for filtering).                                   |
| `sizeNumber`     | `number \| null`  | Editable portion count, up to two decimals (e.g. `3` for "3 Portionen", `2.5`). `null` = fixed descriptor. |
| `sizeText`       | `string \| null`  | TagText-formatted label (e.g. `"{Portionen}"`, `"28 cm {Springform}"`).         |
| `sizeNote`       | `string \| null`  | TagText reference size or form shown next to the servings (e.g. `"1 {Auflaufform} (30×20 cm)"`), display only, never scaled (#634). |
| `notes`          | `string[]`        | Free-text notes. May contain `{tagId}` tokens.                                  |
| `mainImage`      | `ImageRef \| null` | Hero image for list thumbnail / detail header. `null` = none.                   |
| `images`         | `ImageRef[]`      | Additional gallery images (does not include `mainImage`).                       |
| `sections`       | `Section[]`       | *(Embedded in full responses; omitted in list previews.)*                       |
| `nutrition`      | `Nutrition \| null` | Per serving. Full responses only; `null` = none. Optional on write (see below). |
| `createdAt`      | `timestamp`       | Recipe creation date.                                                           |
| `updatedAt`      | `timestamp`       | Last **content** update (not sharing/permission changes).                       |
| `syncVersion`    | `number`          | Grows with every change visible in the detail for any user (content, ratings, shares, owner). Compare for equality. |

> **Nutrition.** `{ kcal, fat, carbs, protein, sugar?, saturatedFat?, fiber?, salt? }`, all numbers `>= 0` (grams, `kcal` in kcal),
> stored as `recipes.nutrition JSONB`. On `PUT` a missing `nutrition` field keeps the stored value and `null` clears
> it; on `POST` a missing field means none. Copies take it over.

> **Images on read vs. write.** `Recipe` and `RecipePreview` responses embed expanded image references —
> `mainImage: { id, hash, name } | null` and `images: [{ id, hash, name }]` — so the frontend can build the serve URL
> (`GET /images/{hash}`) without a second request. Write bodies (`CreateRecipe`) send bare ids instead:
> `mainImage: ImageId | null` and `images: ImageId[]`. The server expands ids to `ImageRef` objects on the way out.

### Section

| Field         | Type                 | Notes                                      |
|---------------|----------------------|--------------------------------------------|
| `id`          | `SectionId` (int)    | Server-assigned. Unique within the recipe. |
| `name`        | `string \| null`     | Optional section heading (e.g. "Teig").    |
| `ingredients` | `RecipeIngredient[]` | Ordered list.                              |
| `steps`       | `string[]`           | Ordered instruction steps (plain text).    |

### Step (DB-only)

| Field  | Type           | Notes                                       |
|--------|----------------|---------------------------------------------|
| `id`   | `StepId` (int) | Server-assigned. Unique within the section. |
| `text` | `string`       | The instruction text.                       |

> Steps are stored as their own DB rows (not a flat `string[]`) so that per-step
> metadata — like `duration` for recipe-linked timers — can be added later with a
> simple column addition instead of a data migration.
>
> On the wire, however, `Section.steps` is a plain `string[]`: the API serializes
> only the step text, not the row shape. `Step.id` never leaves the server. When
> `Step` gains client-relevant fields (e.g. `duration?: number`), the wire type can
> grow into an object incrementally.

### RecipeIngredient

| Field          | Type                       | Notes                                                                                                             |
|----------------|----------------------------|-------------------------------------------------------------------------------------------------------------------|
| `id`           | `RecipeIngredientId` (int) | Server-assigned. Unique within the recipe.                                                                        |
| `ingredient`   | `IngredientRef \| null`    | Expanded reference `{ id, name }` on read; just `IngredientId` (or `null`) on write. `null` = pure freetext line. |
| `text`         | `string \| null`           | If `ingredient` is set: suffix rendered after the name. If `null`: the freetext ingredient line itself.           |
| `amount`       | `string \| null`           | Quantity as string (e.g. `"500"`, `"2-3"`). String to preserve formatting.                                        |
| `amountPrefix` | `string \| null`           | Prefix before amount (e.g. `"ca."`).                                                                              |
| `unit`         | `string \| null`           | Unit string (e.g. `"g"`, `"EL"`, `"Stück"`).                                                                      |
| `displayName`  | `string \| null`           | Only with `ingredient`: the catalog alias the line was entered with (e.g. `"Mehl"` for "Weizenmehl Type 405"), shown instead of the name. `null` = catalog name (with plural rule). Optional on write, see `POST /recipes`. |

### Ingredient (Catalog)

| Field              | Type                         | Notes                                                                                                                                                     |
|--------------------|------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------|
| `id`               | `IngredientId` (int)         | Server-assigned.                                                                                                                                          |
| `name`             | `string`                     | Display name, singular (e.g. "Zwiebel"). Unique case-insensitively.                                                                                       |
| `plural`           | `string \| null`             | Plural form; `null` = same as `name`.                                                                                                                     |
| `weightPlural`     | `boolean \| null`            | With a weight or volume unit: `true` shows the plural ("250 g Champignons"), `false` the singular ("300 g Hähnchenbrust"). Always `null` when `plural` is. |
| `category`         | `IngredientCategory`         | See below. Entries from before the catalog extension are `sonstiges`.                                                                                     |
| `aliases`          | `string[]`                   | Synonyms (e.g. "Gemüsezwiebel"). Unique case-insensitively, never equal to any ingredient's `name`.                                                       |
| `densityGPerMl`    | `number \| null`             | Grams per millilitre, for volume ↔ weight.                                                                                                                |
| `pieceWeightG`     | `number \| null`             | Grams of one piece.                                                                                                                                       |
| `unitWeights`      | `{ unit, grams }[]`          | Grams of one unit (e.g. `{ "unit": "stück", "grams": 80 }`). `unit` is normalized like the FE's `normalizeUnit`: trimmed, lowercase, trailing dot removed. |
| `nutritionPer100g` | `NutritionPer100g \| null`   | `{ kcal, fat, saturatedFat, carbs, sugar, protein, fiber, salt }`, each `number \| null` (fat … salt in grams; `saturatedFat` is part of `fat`). `null` when every value is unknown.                       |
| `nutritionSource`  | `string \| null`             | Where the nutrition values come from (e.g. "USDA FDC 170000").                                                                                            |

`null` always means "unknown", never 0.

`IngredientCategory` is one of: `gemuese`, `obst`, `kraeuter`, `gewuerze`, `getreide_mehl`, `nudeln_reis`,
`huelsenfruechte`, `nuesse_samen`, `milchprodukte_eier`, `fleisch`, `fisch`, `oele_fette`, `backzutaten`,
`brot_backwaren`, `zucker_suesses`, `saucen_wuerzmittel`, `getraenke`, `sonstiges`.

> The ingredient catalog is a **fixed global list**, curated server-side through migrations
> (`src/db/migrations/014_ingredient_catalog.sql` defines the schema, the generated
> `015_ingredient_starter_list.sql` loads the starter list, see `05_Ingredient_Catalog_Data.md`). Users cannot add to it.
> Recipe saves link free-text lines that name exactly one entry (name, plural or alias) automatically; see
> `POST /recipes` in `02_API_Design.md`.

**Storage** (migration 014):

- `ingredients`: the fields above as columns (`name_plural`, `weight_plural`, `category`, `density_g_per_ml NUMERIC(5,3)`,
  `piece_weight_g NUMERIC(7,1)`, `kcal_100g NUMERIC(6,1)`, `fat_100g` … `fiber_100g NUMERIC(5,1)`, `salt_100g NUMERIC(5,2)`,
  `nutrition_source`, `created_at`, `updated_at`; `saturated_fat_100g NUMERIC(5,1)` from 024, at most `fat_100g`). Unique index on `lower(name)`; CHECKs on the category list, non-blank
  names, `weight_plural` only with a plural, positive density/weights and non-negative nutrition values.
- `ingredient_aliases (id, ingredient_id → ingredients ON DELETE CASCADE, alias)`: unique index on `lower(alias)`. Triggers
  on both tables reject an alias that equals a name and a name that equals an alias (case-insensitive).
- `ingredient_unit_weights (ingredient_id → ingredients ON DELETE CASCADE, unit, grams NUMERIC(7,1) > 0)`, primary key
  `(ingredient_id, unit)`. A trigger normalizes `unit` on insert/update.
- Case-insensitive means PostgreSQL's `lower()` under the database's default collation, so non-ASCII letters (Ä, Ü …)
  only fold with a UTF-8 locale (the Docker image's default `en_US.utf8` does).

### IngredientRef (Response-only)

The expanded inline reference in each `RecipeIngredient` response. Carries the `id` (for shopping list / filtering) and
the `name` (so the frontend can render without fetching the catalog).

```
{ id: IngredientId, name: string }
```

### Tag

| Field         | Type             | Notes                                                                        |
|---------------|------------------|------------------------------------------------------------------------------|
| `id`          | `TagId` (string) | `name` without an icon, `name~icon` with one (#763, e.g. `"Vegan~fluent:1f331"`), unique case-insensitively. Ids from before #763 stay, except those 032 renamed (below). |
| `name`        | `string`         | What is shown, searched and compared (`"Vegan"`). Never contains `~` (since migration 032, #764). |
| `icon`        | `string \| null` | Icon ref: `lucide:<name>`, `tabler:<name>`, `fluent:<codepoints>`, `svg:<64 hex>` (operator icons only), or `null`. |
| `svg`         | `Hash \| null`   | Hash/filename of an operator SVG icon (`GET /tags/:id/icon`). `null` = none. Such tags are always listed. |
| `recipeCount` | `number`         | API only: all recipes with this tag, of all users (global like hashtags, #694). |
| `ownCount`    | `number`         | API only: the requesting user's own recipes among them.                      |

> Tags are free: a recipe save creates unknown tags (normalized, in the canonical spelling „Satzanfang groß, Rest
> klein“, at most 40 characters, see `POST /api/v1/recipes`). The database enforces the case-insensitive identity with
> a unique index on `lower(id)` (migration 018, which merged colliding spellings into the curated, else the smallest
> id). Migration 029 (#714) renamed the tags without an icon to the canonical spelling once; curated tags keep the
> admin's name.
>
> **Variants** (#763, #695): „Vegan“, „Vegan 🌱“ and „Vegan 🥦“ are separate tags with the same `name`. The id is
> derived from name and icon, so the FE can build a variant offline. A variant's icon never changes; switching icons
> means switching to another variant. The database holds them together with `CHECK (id = name || coalesce('~' || icon,
> ''))` (migration 031).
>
> **Migration 032** (#764): the formerly curated tags (with an operator SVG) became the variants `Name~svg:<hash>`, and
> legacy ids with a `~` got a `-` instead. Their old ids are kept as **aliases** (`tag_aliases`, DB only): saves map
> old ids in `tags` and in text tokens to the new id, so `"Portionen"` from an old client stores
> `"Portionen~svg:<hash>"`.

> **Important:** Because `tagId = name`, renaming a tag changes its id. In the database `recipe_tags` follows
> (`ON UPDATE CASCADE`, 029), but clients holding the old id only see the new one with the recipe's next sync. If tags
> ever become editable, a separate stable `id` and `label` will be needed.

### UserRating (DB-only)

| Field    | Type       | Notes         |
|----------|------------|---------------|
| `recipe` | `RecipeId` | FK to recipe. |
| `user`   | `UserId`   | FK to user.   |
| `rating` | `number`   | 1.00–5.00 in 0.25 steps; stored as `rating_quarters` (4–20). |

> Never exposed as a standalone wire type. The frontend sees ratings as `recipe.rating[]` (`{ user, rating }`) and
> writes its own via `PUT`/`DELETE /recipes/:id/ratings/me`. Ratings do not touch the recipe's `updatedAt`.

### Note

| Field       | Type                | Notes                                                    |
|-------------|---------------------|----------------------------------------------------------|
| `text`      | `string`            | Private to the user; `""` when there is no note.         |
| `updatedAt` | `timestamp \| null` | `null` when there is no note.                            |

> Stored per (recipe, user) in `recipe_notes`; only the caller's own note is ever returned.

### Comment

| Field       | Type        | Notes                              |
|-------------|-------------|------------------------------------|
| `id`        | `int`       | Server-assigned.                   |
| `user`      | `UserId`    | Author.                            |
| `text`      | `string`    | 1–2000 characters, trimmed.        |
| `createdAt` | `timestamp` | Comments are never edited.         |

### Image

| Field  | Type             | Notes                                           |
|--------|------------------|-------------------------------------------------|
| `id`   | `ImageId` (int)  | Server-assigned.                                |
| `hash` | `Hash` (string)  | Content hash; doubles as filename on disk.      |
| `name` | `string \| null` | Optional display name (e.g. "Fertiger Teller"). |

> The DB row also carries `owner_id` (uploader, used for delete authorization), which is **not** exposed on the wire.

### ImageRef (Response-only)

The image shape embedded in `Recipe` / `RecipePreview` (`mainImage`, `images`). It carries only what the frontend
needs to render — the `hash` for the serve URL and the display `name` — and omits server-only columns such as
`owner_id`.

```
{ id: ImageId, hash: Hash, name: string | null }
```

### UserCategory

| Field        | Type                   | Notes                                        |
|--------------|------------------------|----------------------------------------------|
| `id`         | `UserCategoryId` (int) | Server-assigned.                             |
| `user`       | `UserId`               | Owner.                                       |
| `name`       | `string`               | Display name (e.g. "Favoriten").             |
| `recipes`    | `RecipeId[]`           | Ordered list of the recipe IDs the user sees in this category. |
| `order`      | `int \| null`          | Sort position among the requesting user's categories. |
| `color`      | `string`               | Primary color (hex, e.g. `"#e11d48"`).       |
| `colorLight` | `string \| null`       | Optional light-mode override color.          |
| `colorDark`  | `string \| null`       | Optional dark-mode override color.           |
| `myRole`     | `'owner' \| 'editor' \| 'viewer'` | The requesting user's role (Foodly-FE #871, like the fields below). |
| `shared`     | `bool`                 | Shared with at least one person or group.    |
| `myRecipes`  | `RecipeId[]`           | Of `recipes`, those the user added.          |
| `privateRecipes` | `RecipeId[]`       | Of `recipes`, those the owner cannot pass on. Empty for everyone else. |
| `hasPublicLink` | `bool`              | The category has an active public link (Foodly-FE #872). |

> New accounts start with one ordinary category `Favoriten` (`order` 0, `#e11d48`, empty); see `POST /auth/register`.

### Group

| Field     | Type            | Notes                                                 |
|-----------|-----------------|-------------------------------------------------------|
| `id`      | `GroupId` (int) | Server-assigned.                                      |
| `name`    | `string`        | Display name (e.g. "Familie").                        |
| `owner`   | `UserId`        | Creator of the group. Only the owner can modify it.   |
| `members` | `UserId[]`      | List of member user IDs (does not include the owner). |

Constraints: `name` trimmed, 1–60 characters; at most 50 `members`, only existing users, never the owner. Owner and
members can read a group; only the owner can modify or delete it.

> **Groups ↔ Recipes (Foodly-FE #598, replaces decision F1 a):** A recipe is shared with groups, each with exactly one
> role (`editorGroups`/`viewerGroups`, table `recipe_groups`). Every **current** person of the group, its owner
> included, has that role: someone joining the group gets access at once, someone leaving or removed loses it unless
> they still have access directly or through another group. Several paths combine to the highest role
> (owner > editor > viewer). Deleting a group removes only its shares. The "recipes of a group" are the recipes shared
> with it (`filters.group` in `POST /recipes/search`). Existing individual shares stay individual shares.
>
> *Superseded F1 a (13.12.):* groups were not linked to recipes; sharing via a group added its people one by one, and
> the "recipes of a group" were those every person of the group could access.

---

### MealPlanEntry

A planned recipe or free text for one calendar day and slot (Foodly-FE #658, #841).

| Field       | Type                                     | Notes                                                        |
|-------------|------------------------------------------|--------------------------------------------------------------|
| `id`        | `int`                                    | Server-assigned.                                             |
| `groupId`   | `GroupId \| null`                        | `null` = personal plan of the user.                           |
| `date`      | `string` (`YYYY-MM-DD`)                  | Local calendar day, no time zone.                            |
| `slotId`    | `MealSlotId \| null`                     | A slot of the same plan; `null` = none („Überlegung“).       |
| `meal`      | `"breakfast" \| "lunch" \| "dinner"`      | Always set, for apps from before the slots.                  |
| `position`  | `int`                                    | Order within plan, day and slot; ties by `id`.               |
| `servings`  | `number \| null`                         | Recipe entries only; two decimals like `sizeNumber`.          |
| `text`      | `string \| null`                         | Free-text entries only, 1–120 characters.                     |
| `createdBy` | `UserId \| null`                         | `null` after the author was deleted.                          |
| `recipe`    | `{ id, name, mainImage } \| null`        | `name`/`mainImage` are `null` without access (any more).      |

Constraints: exactly one plan (user or group) and exactly one of recipe and text. Personal plans are read and written
by their user, group plans by every person of the group. Recipes may only be planned where they are visible: to the
user, or to every current person of the group. The entry goes with its group, its recipe and (personal) its user.

### MealSlot

A row of the days of one plan (Foodly-FE #841). Every plan has 1 to 12.

| Field             | Type               | Notes                                                              |
|-------------------|--------------------|--------------------------------------------------------------------|
| `id`              | `int`              | Server-assigned.                                                   |
| `groupId`         | `GroupId \| null`  | `null` = personal plan of the user.                                |
| `name`            | `string`           | Trimmed, 1–30 characters, unique per plan without regard to case.  |
| `icon`            | `string`           | Icon reference as in tags (`lucide:…`, `tabler:…`, `fluent:…`).         |
| `color`           | `string`           | `#rrggbb`.                                                         |
| `position`        | `int`              | Order within the plan.                                             |
| `time`            | `string \| null`   | `HH:MM`, local.                                                    |
| `defaultServings` | `number \| null`   | Two decimals like `sizeNumber`.                                    |
| `entryCount`      | `int`              | All entries in it, past ones too.                                  |

The three standard slots are marked internally (`standard_meal`), so a request with `meal` finds them after a rename.

---

### ShoppingList

A personal or group shopping list (Foodly-FE #659): `id`, `groupId` (`null` = personal), `name` (1–60 characters),
`version` (grows with every change of the list, its items or sources; the `ETag` of `GET /shopping-lists/:id`),
`createdBy`, `updatedAt`, `categoryOrder` (all 18 categories, own or catalog order, #856), `items`. The overview adds
`openCount`/`totalCount` instead of the items and has no `categoryOrder`.

### ShoppingItem

| Field          | Type                  | Notes                                                                 |
|----------------|-----------------------|-----------------------------------------------------------------------|
| `id`           | `int`                 |                                                                       |
| `position`     | `int`                 | Order in the list; ties by `id`.                                      |
| `name`         | `string`              | Display name, also stored for catalog ingredients (1–200 characters). |
| `ingredientId` | `IngredientId \| null` | Catalog ingredient; the key for merging.                             |
| `category`     | `string`              | The list's choice for the ingredient, else the default when it was added. |
| `defaultCategory` | `string`           | The ingredient's catalog category, else `sonstiges`.                  |
| `amount`       | `number \| null`      | Up to three decimals, already scaled by the FE.                       |
| `unit`         | `string \| null`      | Merged amounts of mass/volume are in `g`/`ml`.                        |
| `note`         | `string \| null`      |                                                                       |
| `checked`      | `boolean`             | With `checkedBy`/`checkedAt` while checked.                           |
| `createdBy`, `createdAt` |             |                                                                       |
| `manual`       | `boolean`             | Something without a recipe went into the item (#886).                 |
| `sources`      | `{ recipeId, recipeName \| null, mealPlanEntryId \| null, amount \| null, unit \| null }[]` | `recipeName` only with access. `amount`/`unit`: the recipe's share as sent; `null` = without an amount or unknown. |

Permissions as in the planner: personal lists for their user, group lists for every person of the group.

---

### PublicLink

A public read-only link to a recipe (Foodly-FE #515) or a category (#872). Belongs to the recipe or category, not to its
creator.

| Field       | Type             | Description                                                        |
|-------------|------------------|--------------------------------------------------------------------|
| `id`        | `number`         | Link id (for revoking).                                            |
| `token`     | `string`         | 43 characters, base64url of 32 random bytes; the path segment of the public URL. |
| `createdAt` | `string`         | RFC 3339.                                                          |
| `createdBy` | `UserId \| null` | Who created it; `null` once that account no longer exists.         |
| `expiresAt` | `string \| null` | RFC 3339; `null` = never expires.                                  |

Stored in `recipe_public_links` and `category_public_links` with `revoked_at`; only active links (not revoked, not expired) are returned.

### Invite

An invite link to a recipe (Foodly-FE #868) or a category (#872): accepting it gives `role`. Belongs to the recipe or
category, not to its creator.

| Field       | Type                   | Description                                                        |
|-------------|------------------------|--------------------------------------------------------------------|
| `id`        | `number`               | Invite id (for revoking).                                          |
| `token`     | `string`               | As for `PublicLink`.                                               |
| `role`      | `"editor" \| "viewer"` | The role accepting it gives.                                       |
| `createdAt` | `string`               | RFC 3339.                                                          |
| `createdBy` | `UserId \| null`       | Who created it; `null` once that account no longer exists.         |
| `expiresAt` | `string \| null`       | RFC 3339; `null` = never expires.                                  |
| `maxUses`   | `number \| null`       | 1 to 100 people; `null` = no limit.                                |
| `uses`      | `number`               | People who got their role through it.                              |

Stored in `share_invites` (with `revoked_at`) and `share_invite_uses`; only active invites are returned.

### InvitePreview (Response-only)

What `GET /public/invites/:token` returns: `kind` (`"recipe"` or `"category"`), `title`, `image` (`ImageRef | null`,
`null` for a category), `recipeCount` (`null` for a recipe), `color`, `colorLight`, `colorDark` (those of the category,
all `null` for a recipe), `role`, `inviter: { displayName }`, `expiresAt`.

### AcceptedInvite (Response-only)

What `POST /invites/:token/accept` returns: `kind`, `id` (of the recipe or category), `role` (effective role afterwards), `changed`.

### RecipeSyncState (Response-only)

One entry of `GET /recipes/sync-state` (Foodly-FE #624): `{ id, syncVersion, myRole, myAccessSince }` for every
recipe the user can read. A cached recipe is stale when any of the three differs; `myRole`/`myAccessSince` are per
user and can change without a new `syncVersion` (group membership, shared categories).

### PublicRecipe (Response-only)

What `GET /public/recipes/:token` returns: the recipe content (`name`, `tags`, `source`, `time`, `workMinutes`,
`overallMinutes`, `sizeNumber`, `sizeText`, `sizeNote`, `notes`, `mainImage`, `images`, `sections`, `nutrition`, `updatedAt`) plus
`author: { displayName }`. Each `ingredient` in `sections` is `{ id, name, plural, weightPlural }`, the last two as in the
catalog's `Ingredient` (`null` when it has none). No recipe id, no user ids, no shares, ratings, comments or personal notes.

`POST /recipes/from-public-link` (`{ recipeToken }` or `{ categoryToken, recipeId }`) saves exactly this content as a `Recipe` of the caller. The copy keeps
no reference to the original.

### PublicCategory (Response-only)

What `GET /public/categories/:token` returns (Foodly-FE #872): `name`, `color`, `colorLight`, `colorDark`,
`owner: { displayName }` and `recipes`, each `{ id, name, tags, time, workMinutes, overallMinutes, mainImage }` with the
fields of `Recipe`. Nobody the category is shared with, no user ids.

## Permissions Matrix

| Action                 | Owner | Editor | Viewer | Other |
|------------------------|-------|--------|--------|-------|
| View recipe            | ✅     | ✅      | ✅      | ❌     |
| Edit recipe content    | ✅     | ✅      | ❌      | ❌     |
| Delete recipe          | ✅     | ❌      | ❌      | ❌     |
| Manage editors/viewers | ✅     | ✅      | add viewers only | ❌     |
| Manage public links    | ✅     | ✅      | ❌      | ❌     |
| Manage invite links    | ✅     | ✅      | ❌      | ❌     |
| Rate recipe            | ✅     | ✅      | ✅      | ❌     |
| Copy recipe            | ✅     | ✅      | ✅      | ❌     |
| Own private note       | ✅     | ✅      | ✅      | ❌     |
| Read / write comments  | ✅     | ✅      | ✅      | ❌     |
| Delete any comment     | ✅     | ❌      | ❌      | ❌     |
| Delete own comment     | ✅     | ✅      | ✅      | ❌     |

The columns are the user's **effective** role (`myRole`): the highest over ownership, `editors`/`viewers`, the
groups the recipe is shared with and shared categories (at most the role of the person who added the recipe there). All access checks, lists and searches use one source for it, the database view
`recipe_access`.

`editors` and `viewers` exclude each other: putting a user into one list removes them from the other. A user who
switches roles keeps their `added_at` (`myAccessSince`). The same holds for a group moved between `editorGroups` and
`viewerGroups`.

---

## Collaboration States (derived, not stored)

The frontend derives a recipe's collaboration state from its permission arrays, counting group shares like direct ones
(`editorGroups` as editors, `viewerGroups` as viewers), as the `shareStates` search filter does:

| State           | Condition                                                  |
|-----------------|------------------------------------------------------------|
| `private`       | no `editors`, `viewers`, `editorGroups` or `viewerGroups`  |
| `shared`        | no `editors`/`editorGroups`, some `viewers`/`viewerGroups` |
| `collaborative` | some `editors` or `editorGroups`                           |

This drives UI behavior (e.g. rating display: own rating vs. pooled average).

---

## Open Questions (to resolve with frontend)

- **Timestamps**: `createdAt` and `updatedAt` are needed for dashboard features (Phase 5: "recently created", "recently
  added to"). `updatedAt` should only reflect content changes, not permission changes.
- **`UserCategory` icon**: Categories may get an optional `icon` field in the future.
- **Notification / activity feed**: Needed to inform users when they're added to a recipe/group. DB schema TBD.

