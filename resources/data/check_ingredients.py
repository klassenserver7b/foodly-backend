#!/usr/bin/env python3
"""Checks resources/data/ingredients.json (Foodly ingredient catalog seed). Python 3, no third-party packages.

Carbs follow German labels: without fiber.
Usage: python3 check_ingredients.py [path/to/ingredients.json]
Exit 0 = OK (warnings allowed), 1 = errors. Errors: structure, duplicates, categories, null-vs-0 rule, ranges.
Warnings: plausibility (kcal vs. macros, sugar > carbs …) – review, but they do not fail the check.
"""
import json
import sys
from pathlib import Path

CATEGORIES = {
    'gemuese', 'obst', 'kraeuter', 'gewuerze', 'getreide_mehl', 'nudeln_reis', 'huelsenfruechte', 'nuesse_samen',
    'milchprodukte_eier', 'fleisch', 'fisch', 'oele_fette', 'backzutaten', 'brot_backwaren', 'zucker_suesses',
    'saucen_wuerzmittel', 'getraenke', 'sonstiges',
}
FIELDS = ['name', 'plural', 'weightPlural', 'category', 'aliases', 'densityGPerMl', 'pieceWeightG', 'unitWeights',
          'nutritionPer100g', 'nutritionSource']
NUTRIENTS = ['kcal', 'fat', 'saturatedFat', 'carbs', 'sugar', 'protein', 'fiber', 'salt']

path = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).with_name('ingredients.json'))
data = json.loads(path.read_text(encoding='utf-8'))
errors, warnings = [], []


def err(name, msg):
    errors.append(f'{name}: {msg}')


def warn(name, msg):
    warnings.append(f'{name}: {msg}')


def norm(s):
    return ' '.join(s.strip().lower().split())


if not isinstance(data, list):
    sys.exit('top level must be a JSON array')

seen = {}
for e in data:
    name = e.get('name', '?')
    if list(e.keys()) != FIELDS:
        err(name, f'fields must be exactly {FIELDS}, got {list(e.keys())}')
        continue
    if not isinstance(name, str) or not name.strip() or name != name.strip():
        err(name, 'name empty or padded')
    if '(' in name or ')' in name:
        err(name, 'no parentheses in names')
    if e['category'] not in CATEGORIES:
        err(name, f"unknown category {e['category']}")
    forms = [name] + list(e['aliases'])
    for form in forms:
        k = norm(form)
        if k in seen and seen[k] != name:
            err(name, f'"{form}" already used by "{seen[k]}"')
        seen[k] = name
    if len(set(map(norm, forms))) != len(forms):
        err(name, 'alias duplicates name or another alias')

    plural, wp = e['plural'], e['weightPlural']
    if plural is not None and (not isinstance(plural, str) or not plural.strip()):
        err(name, 'plural must be null or a non-empty string')
    if (plural is None) != (wp is None):
        err(name, 'plural and weightPlural must both be set or both be null')
    if wp is not None and not isinstance(wp, bool):
        err(name, 'weightPlural must be true/false/null')

    d, p = e['densityGPerMl'], e['pieceWeightG']
    if d is not None and not (0.05 <= d <= 2.0):
        err(name, f'density {d} out of range 0.05–2.0')
    if p is not None and not (0 < p <= 20000):
        err(name, f'pieceWeightG {p} out of range')
    units = set()
    for w in e['unitWeights']:
        if set(w) != {'unit', 'grams'} or not w['unit'] or not (isinstance(w['grams'], (int, float)) and w['grams'] > 0):
            err(name, f'bad unitWeight {w}')
        elif norm(w['unit']) in units:
            err(name, f"unit {w['unit']} twice")
        units.add(norm(w.get('unit') or ''))

    n, src = e['nutritionPer100g'], e['nutritionSource']
    if (n is None) != (src is None):
        err(name, 'nutritionPer100g and nutritionSource must both be set or both be null')
    if n is not None:
        if list(n.keys()) != NUTRIENTS:
            err(name, f'nutrition keys must be {NUTRIENTS}')
            continue
        for k, v in n.items():
            if v is not None and not (isinstance(v, (int, float)) and 0 <= v <= (950 if k == 'kcal' else 100)):
                err(name, f'{k}={v} out of range')
        if n['kcal'] is None:
            err(name, 'kcal must be known when nutrition is given')
        if n['saturatedFat'] is not None and (n['fat'] is None or n['saturatedFat'] > n['fat']):
            err(name, f"saturatedFat {n['saturatedFat']} must not exceed fat {n['fat']}")
        f_, c, s, pr, fi = (n[k] for k in ['fat', 'carbs', 'sugar', 'protein', 'fiber'])
        if None not in (f_, c, pr):
            total = f_ + c + pr + (fi or 0)
            if total > 100.5:
                err(name, f'fat+carbs+protein+fiber = {total:.1f} g > 100 g')
            # Carbs without fiber (German labels); fiber counts 2 kcal/g.
            est = 9 * f_ + 4 * c + 4 * pr + 2 * (fi or 0)
            alcoholic = e['category'] == 'getraenke' and n['kcal'] > est + 20
            if not alcoholic and n['kcal'] > 20 and abs(n['kcal'] - est) > max(25, 0.2 * n['kcal']):
                warn(name, f"kcal {n['kcal']} vs. 9·fat+4·carbs+4·protein+2·fiber ≈ {est:.0f}")
        if s is not None and c is not None and s > c + 0.5:
            warn(name, f'sugar {s} > carbs {c}')

for line in warnings:
    print('WARN ', line)
for line in errors:
    print('ERROR', line)
cats = {}
for e in data:
    cats[e['category']] = cats.get(e['category'], 0) + 1
with_n = sum(1 for e in data if e['nutritionPer100g'])
print(f'{len(data)} entries, {sum(len(e["aliases"]) for e in data)} aliases, {with_n} with nutrition, '
      f'{len(warnings)} warnings, {len(errors)} errors')
print(', '.join(f'{k} {v}' for k, v in sorted(cats.items())))
sys.exit(1 if errors else 0)
