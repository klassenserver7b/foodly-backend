#!/usr/bin/env python3
"""Applies a catalog change list from the admin app (format v1, Foodly-FE #529/#704) to the ingredient catalog.

Python 3, no third-party packages. Two steps, see resources/md/05_Ingredient_Catalog_Data.md:

    python3 resources/data/apply_catalog_changes.py merge <list.json>
        Adds the list's new entries and aliases to resources/data/ingredients.json. New entries get empty fields
        (null / []) that you research and fill afterwards; the script prints which.
    python3 resources/data/apply_catalog_changes.py migration <list.json> <NNN_slug>
        From the FINISHED JSON and the list: writes src/db/migrations/<NNN_slug>.sql (a one-off, insert-only
        migration in the style of 022: new entries, aliases, unit weights, links of free-text lines), registers it
        in src/db/mod.rs, then runs gen_ingredients_migration.py (015/024) and check_ingredients.py.

Options for tests: --catalog <path> reads (and for merge writes) another catalog JSON; with migration, --out <path>
writes the SQL there and skips registering and regenerating.
"""
import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
sys.path.insert(0, str(HERE))
from gen_ingredients_migration import NUTRIENT_COLUMNS, normalize_unit, sql_num, sql_text  # noqa: E402

JSON_PATH = HERE / 'ingredients.json'
MIGRATIONS = ROOT / 'src' / 'db' / 'migrations'
DB_MOD = ROOT / 'src' / 'db' / 'mod.rs'
CATEGORIES = {
    'gemuese', 'obst', 'kraeuter', 'gewuerze', 'getreide_mehl', 'nudeln_reis', 'huelsenfruechte', 'nuesse_samen',
    'milchprodukte_eier', 'fleisch', 'fisch', 'oele_fette', 'backzutaten', 'brot_backwaren', 'zucker_suesses',
    'saucen_wuerzmittel', 'getraenke', 'sonstiges',
}
# What a new entry needs researched before `migration` (check_ingredients.py enforces the shape).
TO_FILL = ['weightPlural (if plural is set)', 'densityGPerMl', 'pieceWeightG', 'unitWeights',
           'nutritionPer100g incl. saturatedFat', 'nutritionSource']


class ChangeListError(Exception):
    """A list that cannot be applied; the message names the problem."""


def norm(s):
    """Same comparison as check_ingredients.py: trimmed, lowercase, whitespace collapsed."""
    return ' '.join(s.strip().lower().split())


def load_json(path):
    return json.loads(Path(path).read_text(encoding='utf-8'))


def write_catalog(path, data):
    # Same layout as the checked-in file (indent 1, UTF-8, no trailing newline), so diffs stay small.
    Path(path).write_text(json.dumps(data, ensure_ascii=False, indent=1), encoding='utf-8')


def is_key(s):
    """True if s is what the key expression of GET /admin/ingredient-texts yields (lowercase, trimmed, single
    spaces)."""
    return s == ' '.join(s.split()).lower()


def validate_list(changes):
    """Shape and types of the list, without the catalog. Every string ends up in SQL inside `DO $migration$`, so a
    `$` (recipe text can hold anything) is refused outright."""
    if not isinstance(changes, dict) or changes.get('version') != 1:
        raise ChangeListError('not a change list of version 1')
    for key in ('newEntries', 'newAliases', 'links'):
        items = changes.get(key, [])
        if not isinstance(items, list) or not all(isinstance(item, dict) for item in items):
            raise ChangeListError(f'{key} must be a list of objects')

    def text(value, what, optional=False):
        if value is None and optional:
            return
        if not isinstance(value, str) or not value.strip():
            raise ChangeListError(f'{what} must be a non-empty string{" or null" if optional else ""}, not {value!r}')
        if '$' in value:
            raise ChangeListError(f'{what} {value!r} contains "$", which the migration cannot carry')

    for e in changes.get('newEntries', []):
        text(e.get('name'), 'newEntries: name')
        text(e.get('plural'), f'new entry "{e["name"]}": plural', optional=True)
        aliases = e.get('aliases', [])
        if not isinstance(aliases, list):
            raise ChangeListError(f'new entry "{e["name"]}": aliases must be a list')
        for alias in aliases:
            text(alias, f'new entry "{e["name"]}": alias')
    for a in changes.get('newAliases', []):
        text(a.get('ingredient'), 'newAliases: ingredient')
        text(a.get('alias'), f'newAliases of "{a["ingredient"]}": alias')
    keys = set()
    for link in changes.get('links', []):
        text(link.get('key'), 'links: key')
        key = link['key']
        if not is_key(key):
            raise ChangeListError(f'links: key {key!r} is not a key of GET /admin/ingredient-texts '
                                  '(lowercase, trimmed, single spaces)')
        if key in keys:
            raise ChangeListError(f'links: key "{key}" twice')
        keys.add(key)
        text(link.get('ingredient'), f'links: ingredient for key "{key}"')
        for field in ('displayName', 'suffix'):
            # An empty suffix means "no text left", the same as null.
            if field == 'suffix' and isinstance(link.get(field), str) and not link[field].strip():
                link[field] = None
            text(link.get(field), f'links: {field} for key "{key}"', optional=True)


def catalog_forms(data):
    """Every name, plural and alias of the catalog, normalized, mapped to its entry's name."""
    forms = {}
    for e in data:
        for form in [e['name'], e['plural'], *e['aliases']]:
            if form:
                forms.setdefault(norm(form), e['name'])
    return forms


def check_names(changes, data):
    """Raises ChangeListError for unknown target names, collisions and bad entries. Returns the set of known names
    (catalog plus new entries), normalized."""
    forms = catalog_forms(data)
    names = {norm(e['name']) for e in data}

    def claim(form, owner, what):
        k = norm(form)
        if not k:
            raise ChangeListError(f'{what} of "{owner}" is empty')
        if k in forms and forms[k] != owner:
            raise ChangeListError(f'{what} "{form}" of "{owner}" is already used by "{forms[k]}"')
        if k in forms and forms[k] == owner and what != 'name':
            raise ChangeListError(f'{what} "{form}" is already a form of "{owner}"')
        forms[k] = owner

    for e in changes.get('newEntries', []):
        name = e.get('name')
        if not isinstance(name, str) or not name.strip() or name != name.strip() or '(' in name or ')' in name:
            raise ChangeListError(f'new entry name {name!r} must be trimmed, non-empty, without parentheses')
        if norm(name) in forms:
            raise ChangeListError(f'new entry "{name}" is already used by "{forms[norm(name)]}"')
        if e.get('category') not in CATEGORIES:
            raise ChangeListError(f'new entry "{name}": unknown category {e.get("category")!r}')
        plural = e.get('plural')
        if plural is not None and (not isinstance(plural, str) or not plural.strip()):
            raise ChangeListError(f'new entry "{name}": plural must be null or a non-empty string')
        claim(name, name, 'name')
        if plural is not None:
            claim(plural, name, 'plural')
        for alias in e.get('aliases', []):
            claim(alias, name, 'alias')
        names.add(norm(name))

    for a in changes.get('newAliases', []):
        if norm(a.get('ingredient') or '') not in names:
            raise ChangeListError(f'newAliases: unknown ingredient "{a.get("ingredient")}"')
        owner = next(n for n in [e['name'] for e in data] + [e['name'] for e in changes.get('newEntries', [])]
                     if norm(n) == norm(a['ingredient']))
        claim(a.get('alias') or '', owner, 'alias')

    for link in changes.get('links', []):
        if norm(link['ingredient']) not in names:
            raise ChangeListError(f'links: unknown ingredient "{link["ingredient"]}" for key "{link["key"]}"')
    return names


def merge(changes, data):
    """Returns (new catalog, checklist lines). New entries go to the end of their category's block."""
    validate_list(changes)
    check_names(changes, data)
    data = [dict(e, aliases=list(e['aliases'])) for e in data]
    for a in changes.get('newAliases', []):
        entry = next(e for e in data if norm(e['name']) == norm(a['ingredient'])) if any(
            norm(e['name']) == norm(a['ingredient']) for e in data) else None
        if entry is not None:
            entry['aliases'].append(a['alias'])
    checklist = []
    for new in changes.get('newEntries', []):
        aliases = list(new.get('aliases', [])) + [a['alias'] for a in changes.get('newAliases', [])
                                                   if norm(a['ingredient']) == norm(new['name'])]
        entry = {
            'name': new['name'], 'plural': new.get('plural'), 'weightPlural': None, 'category': new['category'],
            'aliases': aliases, 'densityGPerMl': None, 'pieceWeightG': None, 'unitWeights': [],
            'nutritionPer100g': None, 'nutritionSource': None,
        }
        last = max((i for i, e in enumerate(data) if e['category'] == new['category']), default=len(data) - 1)
        data.insert(last + 1, entry)
        checklist.append(f'{new["name"]} ({new["category"]}): fill {", ".join(TO_FILL)}')
    return data, checklist


def sql_values(rows, casts=None):
    """A VALUES list; casts on the first row fix the column types even where a column starts with NULL."""
    if casts:
        rows = [[f'{c}::{t}' for c, t in zip(rows[0], casts)]] + rows[1:]
    return ',\n'.join('        (' + ', '.join(row) + ')' for row in rows)


def migration_sql(changes, data, claim, list_name):
    """The one-off migration for a finished catalog. Insert-only; see the header it writes."""
    validate_list(changes)
    by_name = {norm(e['name']): e for e in data}
    new_entries = []
    for new in changes.get('newEntries', []):
        entry = by_name.get(norm(new['name']))
        if entry is None:
            raise ChangeListError(f'new entry "{new["name"]}" is not in the catalog: run merge first')
        new_entries.append(entry)
    for item in changes.get('newAliases', []) + changes.get('links', []):
        if norm(item['ingredient']) not in by_name:
            raise ChangeListError(f'unknown ingredient "{item["ingredient"]}": run merge first')
    for link in changes.get('links', []):
        # The name or plural as spelling is the same as none (display_name stays NULL); anything else must be one of
        # the entry's aliases or of the list's new aliases for it.
        entry = by_name[norm(link['ingredient'])]
        display = link.get('displayName')
        forms = [entry['name'], entry['plural'] or '', *entry['aliases'],
                 *(a['alias'] for a in changes.get('newAliases', []) if norm(a['ingredient']) == norm(entry['name']))]
        if display is not None and norm(display) not in map(norm, forms):
            raise ChangeListError(f'links: displayName "{display}" for key "{link["key"]}" is not an alias of '
                                  f'"{link["ingredient"]}"')

    nutrient_columns = NUTRIENT_COLUMNS + [('saturatedFat', 'saturated_fat_100g', 1)]
    columns = (['name', 'name_plural', 'weight_plural', 'category', 'density_g_per_ml', 'piece_weight_g']
               + [col for _, col, _ in nutrient_columns] + ['nutrition_source'])
    casts = ['text', 'text', 'boolean', 'text', 'numeric', 'numeric'] + ['numeric'] * len(nutrient_columns) + ['text']
    parts = []

    if new_entries:
        rows = []
        for e in new_entries:
            n = e['nutritionPer100g'] or {}
            row = ([sql_text(e['name']), sql_text(e['plural']),
                    'NULL' if e['weightPlural'] is None else ('true' if e['weightPlural'] else 'false'),
                    sql_text(e['category']), sql_num(e['densityGPerMl'], 3, positive=True),
                    sql_num(e['pieceWeightG'], 1, positive=True)]
                   + [sql_num(n.get(key), places) for key, _, places in nutrient_columns]
                   + [sql_text(e['nutritionSource'])])
            rows.append(row)
        cols = ', '.join(columns)
        parts.append(f"""    -- New entries; a name already taken as a name or an alias is skipped (with it, aliases and unit
    -- weights then go to the entry of that name, if any).
    INSERT INTO ingredients ({cols})
    SELECT {', '.join('v.' + c for c in columns)}
    FROM (VALUES
{sql_values(rows, casts)}
    ) AS v ({cols})
    WHERE NOT EXISTS (SELECT 1 FROM ingredients i WHERE lower(i.name) = lower(v.name))
      AND NOT EXISTS (SELECT 1 FROM ingredient_aliases a WHERE lower(a.alias) = lower(v.name))
    ON CONFLICT ((lower(name))) DO NOTHING;""")

    alias_rows = [(e['name'], a) for e in new_entries for a in e['aliases']]
    alias_rows += [(by_name[norm(a['ingredient'])]['name'], a['alias']) for a in changes.get('newAliases', [])
                   if (by_name[norm(a['ingredient'])]['name'], a['alias']) not in alias_rows]
    if alias_rows:
        rows = [[sql_text(n), sql_text(a), str(i)] for i, (n, a) in enumerate(alias_rows)]
        parts.append(f"""    -- Aliases; one already taken as a name, a plural or an alias is skipped. Ids follow the list order.
    INSERT INTO ingredient_aliases (ingredient_id, alias)
    SELECT i.id, v.alias
    FROM (VALUES
{sql_values(rows, ['text', 'text', 'int'])}
    ) AS v (name, alias, ord)
    JOIN ingredients i ON lower(i.name) = lower(v.name)
    WHERE NOT EXISTS (SELECT 1 FROM ingredients n
                      WHERE lower(n.name) = lower(v.alias) OR lower(n.name_plural) = lower(v.alias))
    ORDER BY v.ord
    ON CONFLICT ((lower(alias))) DO NOTHING;""")

    unit_rows = [[sql_text(e['name']), sql_text(normalize_unit(w['unit'])), sql_num(w['grams'], 1, positive=True)]
                 for e in new_entries for w in e['unitWeights']]
    if unit_rows:
        parts.append(f"""    INSERT INTO ingredient_unit_weights (ingredient_id, unit, grams)
    SELECT i.id, v.unit, v.grams
    FROM (VALUES
{sql_values(unit_rows, ['text', 'text', 'numeric'])}
    ) AS v (name, unit, grams)
    JOIN ingredients i ON lower(i.name) = lower(v.name)
    ON CONFLICT (ingredient_id, unit) DO NOTHING;""")

    links = changes.get('links', [])
    if links:
        table = 'catalog_links_' + re.sub(r'[^a-z0-9_]', '_', claim.lower())
        rows = [[sql_text(link['key']), sql_text(by_name[norm(link['ingredient'])]['name']),
                 sql_text(link.get('displayName')), sql_text(link.get('suffix'))] for link in links]
        parts.append(f"""    -- Links of free-text lines (spec "Migration der Verknüpfungen"): lines whose key (the expression of
    -- GET /admin/ingredient-texts) matches get the ingredient and keep only the suffix as text. Lines that are
    -- linked already are never touched. display_name only if the alias really exists (it may have been skipped),
    -- set in a second UPDATE because 023's trigger clears it whenever ingredient_id changes.
    CREATE TEMP TABLE {table} (row_id bigint, ingredient_id bigint, suffix text, display_name text) ON COMMIT DROP;
    INSERT INTO {table} (row_id, ingredient_id, suffix, display_name)
    SELECT ri.id, i.id, v.suffix, a.alias
    FROM (VALUES
{sql_values(rows, ['text'] * 4)}
    ) AS v (key, name, display_name, suffix)
    JOIN ingredients i ON lower(i.name) = lower(v.name)
    JOIN recipe_ingredients ri ON ri.ingredient_id IS NULL AND ri.text IS NOT NULL
        AND lower(regexp_replace(btrim(ri.text), '\\s+', ' ', 'g')) = v.key
    LEFT JOIN ingredient_aliases a ON a.ingredient_id = i.id AND lower(a.alias) = lower(v.display_name);

    UPDATE recipe_ingredients ri SET ingredient_id = l.ingredient_id, text = l.suffix
    FROM {table} l WHERE ri.id = l.row_id;
    UPDATE recipe_ingredients ri SET display_name = l.display_name
    FROM {table} l WHERE ri.id = l.row_id AND l.display_name IS NOT NULL;""")

    if not parts:
        raise ChangeListError('the list changes nothing')
    body = '\n\n'.join(parts)
    # Catalog fields of new entries are not checked by validate_list; nothing may end the dollar quote.
    if '$' in body:
        raise ChangeListError('a value contains "$", which the migration cannot carry')
    return f"""-- GENERATED by resources/data/apply_catalog_changes.py from the catalog change list {list_name}
-- (admin app, Foodly-FE #529). Review it like hand-written SQL; regenerate rather than edit.
--
-- The JSON has the additions too, so on a fresh database the regenerated 015 has them already and this only
-- links free-text lines (none there). Only adds rows and links unlinked lines, never changes existing catalog
-- rows. One-off data migration (see 008): the claim makes it run once.

DO $migration$
BEGIN
    INSERT INTO data_migrations (name) VALUES ('{claim}') ON CONFLICT (name) DO NOTHING;
    IF NOT FOUND THEN
        RETURN;
    END IF;

{body}
END
$migration$;
"""


def register(slug):
    """Adds the migration to MIGRATIONS in src/db/mod.rs after the last entry, unless it is there."""
    line = f'    include_str!("migrations/{slug}.sql"),\n'
    text = DB_MOD.read_text(encoding='utf-8')
    if line in text:
        return
    last = text.rindex('    include_str!("migrations/')
    end = text.index('\n', last) + 1
    DB_MOD.write_text(text[:end] + line + text[end:], encoding='utf-8')


def run(script, *args):
    result = subprocess.run([sys.executable, str(HERE / script), *args], capture_output=True, text=True)
    sys.stdout.write(result.stdout)
    sys.stderr.write(result.stderr)
    if result.returncode != 0:
        sys.exit(f'{script} failed')


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('step', choices=['merge', 'migration'])
    parser.add_argument('list', help='the change list (JSON, version 1)')
    parser.add_argument('slug', nargs='?', help='migration: file name without .sql, e.g. 029_catalog_changes')
    parser.add_argument('--catalog', default=str(JSON_PATH))
    parser.add_argument('--out', help='migration: write the SQL here, do not register or regenerate')
    args = parser.parse_args(argv)
    changes = load_json(args.list)
    data = load_json(args.catalog)
    try:
        if args.step == 'merge':
            merged, checklist = merge(changes, data)
            write_catalog(args.catalog, merged)
            print(f'merged {len(changes.get("newEntries", []))} new entries and '
                  f'{len(changes.get("newAliases", []))} aliases into {args.catalog}')
            for line in checklist:
                print('TODO', line)
            if checklist:
                print('then: apply_catalog_changes.py migration <list.json> <NNN_slug>')
            return
        if not args.slug or not re.fullmatch(r'\d{3}_[a-z0-9_]+', args.slug):
            raise ChangeListError('migration needs a slug like 029_catalog_changes')
        if not args.out:
            if args.catalog != str(JSON_PATH):
                raise ChangeListError('--catalog needs --out (015/024 are always generated from ingredients.json)')
            taken = sorted(p.name for p in MIGRATIONS.glob(f'{args.slug[:3]}_*.sql'))
            if taken:
                raise ChangeListError(f'migration number {args.slug[:3]} is taken ({", ".join(taken)}); '
                                      'use the next free one')
            run('check_ingredients.py', args.catalog)
        sql = migration_sql(changes, data, args.slug, Path(args.list).name)
    except ChangeListError as e:
        sys.exit(f'error: {e}')
    if args.out:
        Path(args.out).write_text(sql, encoding='utf-8')
        print(f'wrote {args.out}')
        return
    path = MIGRATIONS / f'{args.slug}.sql'
    path.write_text(sql, encoding='utf-8')
    register(args.slug)
    print(f'wrote {path.relative_to(ROOT)} and registered it in src/db/mod.rs')
    run('gen_ingredients_migration.py')
    run('check_ingredients.py', args.catalog)


if __name__ == '__main__':
    main()
