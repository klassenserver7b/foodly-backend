# Ingredient Catalog Data (Starter List)

The ingredient catalog's content lives in `resources/data/ingredients.json` (one object per ingredient, fields and
conventions below). It reaches the database through **generated** data migrations,
`src/db/migrations/015_ingredient_starter_list.sql` and, for `saturatedFat`, `024_ingredient_saturated_fat.sql`. Never
edit them by hand.

## Files

| File                                          | Role                                                                    |
|-----------------------------------------------|-------------------------------------------------------------------------|
| `resources/data/ingredients.json`             | The data (687 ingredients, 985 aliases). Source of truth.               |
| `resources/data/check_ingredients.py`         | Validates the JSON: structure, unique names/aliases, ranges, kcal plausibility. Exit 0 = OK. |
| `resources/data/gen_ingredients_migration.py` | Runs the check, then writes migrations 015 and 024 from the JSON.       |

Both scripts need only Python 3 (no packages).

```bash
python3 resources/data/gen_ingredients_migration.py          # regenerate 015 and 024 after editing the JSON
python3 resources/data/gen_ingredients_migration.py --check  # exit 1 if 015 or 024 does not match the JSON
```

`cargo test` runs the `--check` mode (`test_ingredient_starter_list_migration_is_generated_from_json`), so a JSON change
without a regenerated migration, or a JSON that fails the check, fails the tests. It needs `python3` on the `PATH`.

## Data conventions

- `null` means unknown, never 0. `plural` and `weightPlural` are both `null` for uncountable ingredients.
- Carbohydrates are given **without fiber** (German labelling); do not subtract fiber again.
- `saturatedFat` (g per 100 g, "davon gesättigte Fettsäuren") is part of `fat` and never larger. It is not in the
  same column as the rest: 015 runs before the column exists and ignores it; 024 adds `saturated_fat_100g` and fills
  it from this file (Foodly-FE #618, see below).
- `pieceWeightG` is the weight a recipe means (avocado/banana: flesh; citrus fruit/potatoes: whole).
- `unitWeights[].unit` uses the FE's short forms (`Pck.`, `Bd.`, `St.` …). The generator writes them normalized like
  `normalizeUnit` in the FE (trim, lowercase, one trailing dot removed), and the trigger from 014 does the same.
- Numbers are rounded half away from zero to the column scales of 014 (density 3 places, salt 2, everything else 1),
  so the migration shows exactly what is stored.

## How the migration behaves

- **Runs once.** It claims `015_ingredient_starter_list` in `data_migrations` (pattern from 008) and does nothing when
  the claim already exists. An ingredient deleted later therefore does not come back on the next start.
- **Safe on a database with ingredients.** A JSON entry whose name already exists case-insensitively, as a name or as an
  alias, is skipped together with its aliases and unit weights; existing rows are never changed. An alias that is
  already taken (as an alias or a name) is skipped. The whole migration runs in one transaction.
- **Triggers:** 014's name/alias collision triggers take one advisory lock per row, which for ~1,650 rows can exhaust
  the shared lock table when several test databases migrate in parallel. 015 disables those two triggers inside its
  transaction, enforces the rule itself, verifies it at the end (no alias equals a name) and re-enables them.
- **Identity sequences** are moved past existing ids first, in case rows were inserted with explicit ids.
- **Changing the data later:** a new migration is needed (see "Later additions"), since 015 has already run on every existing database.
  Regenerating 015 only affects fresh databases.

## Later additions

| Migration                     | Adds                                                                              |
|-------------------------------|-----------------------------------------------------------------------------------|
| `022_ingredient_aliases.sql`  | 20 aliases (Quark, Gelatine, Möhren, Wraps … , Foodly-FE #612) and Frühlingszwiebel `Stange` = 15 g. |
| `024_ingredient_saturated_fat.sql` | Column `saturated_fat_100g` (scale of `fat_100g`, CHECK `>= 0` and `<= fat_100g`) and its 660 values (Foodly-FE #618). |

Each addition goes into the JSON (so the regenerated 015 has it on fresh databases) **and** into a hand-written
one-off migration for existing databases, which on a fresh database finds everything present and adds nothing. Like
015 it only inserts: an alias already taken as a name, plural or alias is skipped, as is a unit the ingredient already
has; existing rows are never changed. `test_ingredient_aliases_612_*` remove the additions, rerun 022 and compare the
catalog with the fresh one, so the migration and the JSON cannot drift apart.

024 is **generated** like 015 (a new nutrient touches almost every entry). Its fill is a one-off (claim
`024_ingredient_saturated_fat`) that matches entries by name (case-insensitively) and only sets the value where it is
still `NULL` and the stored `fat_100g` is known and at least the value; other rows (live data, names 015 skipped) keep
`NULL` instead of failing the start. On a fresh database it fills every entry 015 created. Since 024 has run
everywhere, an entry added later needs its `saturated_fat_100g` in the hand-written migration as well.

## Finding what to add

Admins see which free texts recipes use and how often catalog entries are used through
`GET /admin/ingredient-texts` and `GET /admin/ingredient-usage` (aggregates only, Foodly-FE #703, see
`02_API_Design.md`, Admin → Ingredient analysis). The `key` of a free text is the match key for linking those lines
in a later migration (`lower(regexp_replace(btrim(text), '\s+', ' ', 'g'))`); use exactly that expression.

## Licence and origin

- Nutrition values with `nutritionSource` `USDA FDC <id>` come from USDA FoodData Central
  (<https://fdc.nal.usda.gov/>), published by the U.S. Department of Agriculture under CC0 1.0 (public domain). The FDC
  id points to the exact food record.
- `saturatedFat` of USDA entries is the record's "Fatty acids, total saturated" (SR Legacy, nutrient 606). Eight
  USDA records have no such value (Feldsalat, Mu-Err-Pilz getrocknet, Pfifferlinge, Shiitake, Kirschsaft, Edamame,
  Medjool-Dattel, Sriracha); for them, and for all `Schätzung` entries, `saturatedFat` is an estimate.
- Values whose `nutritionSource` starts with `Schätzung` are estimates (typical German label values), not taken from a
  database. The FE marks all values with "≈".
- Names, aliases, categories, densities and weights were compiled for Foodly and reviewed by Kolja
  (Stortox/foodly-backend#12).

## Dev seed

`resources/mock/seed.sql` (`cargo run --bin seed`) references catalog ingredients by name, not by id, because the ids
come from this migration. Mock names that are not in the catalog are added by the seed for local use only.
