-- More aliases and one unit weight for the ingredient catalog (Foodly-FE #612).
--
-- 015 has already run on every existing database, so the additions to ingredients.json reach them
-- here; on a fresh database the regenerated 015 has inserted them already and this finds nothing to
-- do. Only adds rows, never changes existing ones. An alias that is already taken as a name, a plural
-- or an alias is skipped, as is a unit the ingredient already has (units are compared normalized by
-- 014's trigger), and a missing target ingredient simply matches nothing.
--
-- One-off data migration (see 008): if an admin removes one of these aliases later, it stays removed.

DO $migration$
BEGIN
    INSERT INTO data_migrations (name) VALUES ('022_ingredient_aliases') ON CONFLICT (name) DO NOTHING;
    IF NOT FOUND THEN
        RETURN;
    END IF;

    -- 014's collision triggers stay on (a few rows only); the NOT EXISTS keeps them from firing, and
    -- ON CONFLICT covers an alias that is already taken.
    INSERT INTO ingredient_aliases (ingredient_id, alias)
    SELECT i.id, v.alias
    FROM (VALUES
        ('Magerquark', 'Quark', 1),
        ('Magerquark', 'Speisequark', 2),
        ('Blattgelatine', 'Gelatine', 3),
        ('Vanillepuddingpulver', 'Puddingpulver', 4),
        ('Vanillepuddingpulver', 'Vanillepudding', 5),
        ('Vanillepuddingpulver', 'Sahnepuddingpulver', 6),
        ('Vanillepuddingpulver', 'Puddingpulver Sahne', 7),
        ('Paprikapulver edelsüß', 'Paprikagewürz', 8),
        ('Frühlingszwiebel', 'Lauchzwiebeln', 9),
        ('Knoblauch', 'Knoblauchzehen', 10),
        ('Karotte', 'Möhren', 11),
        ('Paprika', 'Paprikaschoten', 12),
        ('Brötchen', 'Semmeln', 13),
        ('Weizentortilla', 'Wraps', 14),
        ('Gewürznelke', 'Nelken', 15),
        ('Chilischote', 'Chilli', 16),
        ('Crème fraîche', 'Creme fraiche', 17),
        ('Crème fraîche', 'Crème fraiche', 18),
        ('Gelierzucker 1:1', 'Gelierzucker', 19),
        ('Kichererbsen aus der Dose', 'Kichererbsen', 20)
    ) AS v (name, alias, ord)
    JOIN ingredients i ON lower(i.name) = lower(v.name)
    WHERE NOT EXISTS (SELECT 1 FROM ingredients n
                      WHERE lower(n.name) = lower(v.alias) OR lower(n.name_plural) = lower(v.alias))
    -- Alias ids follow the order of each entry's aliases in the JSON; the API lists aliases by id.
    ORDER BY v.ord
    ON CONFLICT ((lower(alias))) DO NOTHING;

    -- "4 Stangen Lauchzwiebeln": one stalk is the piece weight (15 g); "Bd." = 120 g stays.
    INSERT INTO ingredient_unit_weights (ingredient_id, unit, grams)
    SELECT i.id, 'stange', 15.0
    FROM ingredients i
    WHERE lower(i.name) = lower('Frühlingszwiebel')
    ON CONFLICT (ingredient_id, unit) DO NOTHING;
END
$migration$;
