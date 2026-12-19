-- Seed users get pepper-bound argon2id password hashes generated at
-- seed time (see `hash_password`), so they can actually log in with
-- `password123`. Because the pepper is server-specific (generated on
-- first run and stored in .env), seed.sql must NOT hardcode hashes.
-- The `{{PASSWORD_HASH}}` placeholder is substituted by `cargo run --bin seed`.
-- Seeded users get identity-generated ids: a real account may already own one
-- of these emails (under any id), so explicit ids could collide with either
-- the primary key or the email unique constraint. Email is the stable key;
-- every later reference to a seeded user resolves it by email below.
INSERT INTO users (name, email, password_hash) VALUES
    ('Mock User', 'user1@example.com', '{{PASSWORD_HASH}}'),
    ('User 2', 'user2@example.com', '{{PASSWORD_HASH}}'),
    ('User 3', 'user3@example.com', '{{PASSWORD_HASH}}')
ON CONFLICT (email) DO NOTHING;
-- With no explicit ids above the sequence is already correct; setting it
-- anyway guarantees a manually inserted row with a higher id is never
-- handed out twice.
SELECT setval(pg_get_serial_sequence('users', 'id'), (SELECT MAX(id) FROM users));
INSERT INTO tags (id) VALUES ('Hauptgericht') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Italienisch') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Vegetarisch') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Backen') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Dessert') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Schnell') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Portionen') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Springform') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Backzeit') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Kochzeit') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Formgröße') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Salat') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Suppe') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Vegan') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Indisch') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Mexikanisch') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Vorspeise') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Frühstück') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Asiatisch') ON CONFLICT DO NOTHING;
INSERT INTO tags (id) VALUES ('Stück') ON CONFLICT DO NOTHING;
-- Recipes reference catalog ingredients by name (the catalog comes from migration 015); seed_ingredient(n)
-- maps the old mock ids to them. Names missing from the catalog are added for the mock data only.
CREATE TEMP TABLE seed_ingredient_ids (seed_id INT PRIMARY KEY, name TEXT NOT NULL);
INSERT INTO seed_ingredient_ids (seed_id, name) VALUES
    (1, 'Spaghetti'),
    (2, 'Rinderhackfleisch'),
    (3, 'Stückige Tomaten'),
    (4, 'Zwiebel'),
    (5, 'Knoblauch'),
    (6, 'Olivenöl'),
    (7, 'Tomatenmark'),
    (8, 'Parmesan'),
    (9, 'Basilikum'),
    (10, 'Weizenmehl Type 405'),
    (11, 'Zucker'),
    (12, 'Butter'),
    (13, 'Ei'),
    (14, 'Milch'),
    (15, 'Backpulver'),
    (16, 'Zartbitterschokolade'),
    (17, 'Salz'),
    (18, 'Kartoffel'),
    (19, 'Paprika'),
    (20, 'Tomate'),
    (21, 'Gurke'),
    (22, 'Rote Zwiebel'),
    (23, 'Feta'),
    (24, 'Oliven'),
    (25, 'Oregano getrocknet'),
    (26, 'Hokkaido-Kürbis'),
    (27, 'Karotte'),
    (28, 'Gemüsebrühe'),
    (29, 'Kokosmilch'),
    (30, 'Ingwer'),
    (31, 'Hähnchenbrust'),
    (32, 'Currypulver'),
    (33, 'Basmatireis'),
    (34, 'Avocado'),
    (35, 'Limette'),
    (36, 'Koriander'),
    (37, 'Ahornsirup'),
    (38, 'Romanasalat'),
    (39, 'Croutons'),
    (40, 'Mayonnaise'),
    (41, 'Zitrone'),
    (42, 'Senf'),
    (43, 'Rindergulasch'),
    (44, 'Paprikapulver edelsüß'),
    (45, 'Rinderbrühe'),
    (46, 'Sahne'),
    (47, 'Apfel'),
    (48, 'Zimt'),
    (49, 'Brokkoli'),
    (50, 'Sojasauce'),
    (51, 'Sesamöl'),
    (52, 'Frühlingszwiebel');
INSERT INTO ingredients (name) VALUES ('Croutons') ON CONFLICT ((lower(name))) DO NOTHING;
CREATE OR REPLACE FUNCTION pg_temp.seed_ingredient(seed_id INT) RETURNS BIGINT LANGUAGE sql AS $$
    SELECT i.id FROM seed_ingredient_ids s JOIN ingredients i ON lower(i.name) = lower(s.name) WHERE s.seed_id = $1
$$;
INSERT INTO images (id, hash, name) OVERRIDING SYSTEM VALUE VALUES (1, 'hash_1', 'mock.jpg') ON CONFLICT DO NOTHING;
INSERT INTO images (id, hash, name) OVERRIDING SYSTEM VALUE VALUES (2, 'hash_2', 'mock.jpg') ON CONFLICT DO NOTHING;
INSERT INTO images (id, hash, name) OVERRIDING SYSTEM VALUE VALUES (3, 'hash_3', 'mock.jpg') ON CONFLICT DO NOTHING;
INSERT INTO images (id, hash, name) OVERRIDING SYSTEM VALUE VALUES (4, 'hash_4', 'mock.jpg') ON CONFLICT DO NOTHING;
INSERT INTO images (id, hash, name) OVERRIDING SYSTEM VALUE VALUES (5, 'hash_5', 'mock.jpg') ON CONFLICT DO NOTHING;
INSERT INTO images (id, hash, name) OVERRIDING SYSTEM VALUE VALUES (6, 'hash_6', 'mock.jpg') ON CONFLICT DO NOTHING;
INSERT INTO images (id, hash, name) OVERRIDING SYSTEM VALUE VALUES (7, 'hash_7', 'mock.jpg') ON CONFLICT DO NOTHING;
INSERT INTO images (id, hash, name) OVERRIDING SYSTEM VALUE VALUES (8, 'hash_8', 'mock.jpg') ON CONFLICT DO NOTHING;
INSERT INTO images (id, hash, name) OVERRIDING SYSTEM VALUE VALUES (9, 'hash_9', 'mock.jpg') ON CONFLICT DO NOTHING;
INSERT INTO images (id, hash, name) OVERRIDING SYSTEM VALUE VALUES (10, 'hash_10', 'mock.jpg') ON CONFLICT DO NOTHING;
SELECT setval(pg_get_serial_sequence('images', 'id'), (SELECT MAX(id) FROM images) + 1);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (1, (SELECT id FROM users WHERE email = 'user1@example.com'), 'Spaghetti {Vegan} Bolognese', 'Omas Rezept', '20 min + {Vegan} {Kochzeit} 25 min', 20, 45, 4, '{Vegan} {Portionen}', ARRAY['Schmeckt am nächsten {Vegan} Tag aufgewärmt noch besser. {WIP}']::TEXT[], 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_editors (recipe_id, user_id) VALUES (1, (SELECT id FROM users WHERE email = 'user2@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (1, 'Hauptgericht', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (1, 'Italienisch', 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (1, 'Vegan', 2) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (1, 3, 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (1, 4, 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (1, 5, 2) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (1, 6, 3) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (1, 7, 4) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (1, 8, 5) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (1, 9, 6) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (1, 10, 7) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (1, 1, '{Vegan} Bolognese', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (1, 'Zwiebel und Knoblauch fein hacken.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (1, 'Hackfleisch in Olivenöl krümelig anbraten.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (1, 'Tomatenmark zugeben und kurz mitrösten.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (1, 'Mit den Tomaten ablöschen und 30 Minuten köcheln lassen.', 3) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (1, 'Mit {Vegan} Salz abschmecken.', 4) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (1, pg_temp.seed_ingredient(2), NULL, '500', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (1, pg_temp.seed_ingredient(4), NULL, '1', NULL, NULL, 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (1, pg_temp.seed_ingredient(5), NULL, '2', NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (1, pg_temp.seed_ingredient(3), NULL, '800', 'ca.', 'g', 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (1, pg_temp.seed_ingredient(7), NULL, '2', NULL, 'EL', 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (1, pg_temp.seed_ingredient(6), NULL, '2', NULL, 'EL', 5);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (1, pg_temp.seed_ingredient(17), 'nach {Vegan} Geschmack', NULL, NULL, NULL, 6);
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (2, 1, 'Pasta', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (2, 'Spaghetti nach Packungsangabe in Salzwasser kochen.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (2, 'Mit der Soße und frisch geriebenem Parmesan servieren.', 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (2, pg_temp.seed_ingredient(1), NULL, '500', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (2, pg_temp.seed_ingredient(8), 'zum Servieren', NULL, NULL, NULL, 1);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (2, (SELECT id FROM users WHERE email = 'user1@example.com'), 'Saftiger Schokokuchen', 'https://example.com/schokokuchen', '25 min inkl. {Backzeit} 45 min', 25, 70, NULL, '26 cm {Springform}', ARRAY[]::TEXT[], 2) ON CONFLICT DO NOTHING;
INSERT INTO recipe_viewers (recipe_id, user_id) VALUES (2, (SELECT id FROM users WHERE email = 'user2@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_viewers (recipe_id, user_id) VALUES (2, (SELECT id FROM users WHERE email = 'user3@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (2, 'Backen', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (2, 'Dessert', 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (2, 3, 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (2, 4, 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (2, 5, 2) ON CONFLICT DO NOTHING;
INSERT INTO recipe_images (recipe_id, image_id, position) VALUES (2, 6, 3) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (3, 2, NULL, 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (3, 'Backofen auf 180 °C Ober-/Unterhitze vorheizen.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (3, 'Butter und Zucker schaumig rühren.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (3, 'Eier einzeln unterrühren.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (3, 'Schokolade schmelzen und unterrühren.', 3) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (3, 'Mehl, Backpulver und Milch unterheben.', 4) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (3, 'In die gefettete Springform geben und ca. 45 Minuten backen.', 5) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (3, pg_temp.seed_ingredient(12), NULL, '200', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (3, pg_temp.seed_ingredient(11), NULL, '200', NULL, 'g', 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (3, pg_temp.seed_ingredient(13), NULL, '4', NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (3, pg_temp.seed_ingredient(10), NULL, '250', NULL, 'g', 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (3, pg_temp.seed_ingredient(15), NULL, '1', NULL, 'TL', 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (3, pg_temp.seed_ingredient(16), NULL, '200', NULL, 'g', 5);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (3, pg_temp.seed_ingredient(14), NULL, '100', NULL, 'ml', 6);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (3, (SELECT id FROM users WHERE email = 'user2@example.com'), 'Pfannkuchen', NULL, '25 min', 10, 25, 4, '{Portionen}', ARRAY['Geht auch herzhaft mit Käse und Schinken.']::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_viewers (recipe_id, user_id) VALUES (3, (SELECT id FROM users WHERE email = 'user1@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (3, 'Vegetarisch', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (3, 'Schnell', 1) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (4, 3, NULL, 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (4, 'Mehl, Milch, Eier und Salz zu einem glatten Teig verrühren.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (4, 'Den Teig 10 Minuten quellen lassen.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (4, 'In etwas Butter portionsweise goldbraun ausbacken.', 2) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (4, pg_temp.seed_ingredient(10), NULL, '250', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (4, pg_temp.seed_ingredient(14), NULL, '500', NULL, 'ml', 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (4, pg_temp.seed_ingredient(13), NULL, '3', NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (4, pg_temp.seed_ingredient(17), NULL, '1', NULL, 'Prise', 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (4, pg_temp.seed_ingredient(12), 'zum Braten', NULL, NULL, NULL, 4);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (4, (SELECT id FROM users WHERE email = 'user1@example.com'), 'Ofengemüse', NULL, NULL, 15, 40, 2, '{Portionen}', ARRAY['100 % pflanzlich {Vegan}']::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (4, 'Vegetarisch', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (4, 'Vegan', 1) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (5, 4, NULL, 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (5, 'Gemüse in mundgerechte Stücke schneiden.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (5, 'Mit Öl und Salz mischen, auf ein Blech geben.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (5, 'Bei 200 °C ca. 30 Minuten rösten.', 2) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (5, pg_temp.seed_ingredient(18), NULL, '600', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (5, pg_temp.seed_ingredient(19), NULL, '2', NULL, NULL, 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (5, pg_temp.seed_ingredient(6), 'zum Beträufeln', NULL, NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (5, pg_temp.seed_ingredient(17), 'nach Geschmack', NULL, NULL, NULL, 3);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (5, (SELECT id FROM users WHERE email = 'user1@example.com'), 'Griechischer Bauernsalat', NULL, '20 min', 20, 20, 4, '{Portionen}', ARRAY['Am besten 10 Minuten ziehen lassen, bevor du ihn servierst.']::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (5, 'Salat', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (5, 'Vegetarisch', 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (5, 'Schnell', 2) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (6, 5, NULL, 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (6, 'Tomaten, Gurke und Paprika in mundgerechte Stücke schneiden.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (6, 'Zwiebel in feine Ringe schneiden.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (6, 'Alles mit den Oliven in eine Schüssel geben.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (6, 'Mit Olivenöl, Oregano und Salz mischen.', 3) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (6, 'Feta in Würfeln darüber verteilen.', 4) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (6, pg_temp.seed_ingredient(20), NULL, '4', NULL, NULL, 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (6, pg_temp.seed_ingredient(21), NULL, '1', NULL, NULL, 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (6, pg_temp.seed_ingredient(19), NULL, '1', NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (6, pg_temp.seed_ingredient(22), NULL, '1', NULL, NULL, 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (6, pg_temp.seed_ingredient(23), NULL, '200', NULL, 'g', 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (6, pg_temp.seed_ingredient(24), NULL, '100', NULL, 'g', 5);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (6, pg_temp.seed_ingredient(6), NULL, '4', NULL, 'EL', 6);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (6, pg_temp.seed_ingredient(25), 'getrocknet', '1', NULL, 'TL', 7);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (6, pg_temp.seed_ingredient(17), 'nach Geschmack', NULL, NULL, NULL, 8);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (6, (SELECT id FROM users WHERE email = 'user1@example.com'), 'Kürbissuppe', NULL, '15 min + {Kochzeit} 25 min', 15, 40, 4, '{Portionen}', ARRAY['Mit einem Klecks Kokosmilch und gerösteten Kürbiskernen anrichten.']::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_viewers (recipe_id, user_id) VALUES (6, (SELECT id FROM users WHERE email = 'user2@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (6, 'Suppe', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (6, 'Vegetarisch', 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (6, 'Vegan', 2) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (7, 6, NULL, 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (7, 'Kürbis halbieren, entkernen und in Würfel schneiden (Hokkaido mit Schale).', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (7, 'Karotte, Zwiebel, Knoblauch und Ingwer klein schneiden.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (7, 'Alles in Olivenöl andünsten.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (7, 'Mit Gemüsebrühe ablöschen und 25 Minuten köcheln lassen.', 3) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (7, 'Kokosmilch zugeben und fein pürieren.', 4) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (7, 'Mit Salz abschmecken.', 5) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (7, pg_temp.seed_ingredient(26), NULL, '1', 'ca.', NULL, 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (7, pg_temp.seed_ingredient(27), NULL, '2', NULL, NULL, 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (7, pg_temp.seed_ingredient(4), NULL, '1', NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (7, pg_temp.seed_ingredient(5), NULL, '2', NULL, NULL, 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (7, pg_temp.seed_ingredient(30), 'geschält', '20', NULL, 'g', 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (7, pg_temp.seed_ingredient(28), NULL, '800', NULL, 'ml', 5);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (7, pg_temp.seed_ingredient(29), NULL, '200', NULL, 'ml', 6);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (7, pg_temp.seed_ingredient(6), NULL, '2', NULL, 'EL', 7);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (7, pg_temp.seed_ingredient(17), 'nach Geschmack', NULL, NULL, NULL, 8);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (7, (SELECT id FROM users WHERE email = 'user2@example.com'), 'Hähnchen-Curry mit Reis', NULL, '20 min + {Kochzeit} 20 min', 20, 40, 4, '{Portionen}', ARRAY[]::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_viewers (recipe_id, user_id) VALUES (7, (SELECT id FROM users WHERE email = 'user1@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (7, 'Hauptgericht', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (7, 'Indisch', 1) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (8, 7, 'Curry', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (8, 'Hähnchen in mundgerechte Stücke schneiden.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (8, 'Zwiebel, Knoblauch und Ingwer fein hacken.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (8, 'Hähnchen in Olivenöl rundum anbraten, dann herausnehmen.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (8, 'Zwiebel, Knoblauch und Ingwer andünsten, Currypulver kurz mitrösten.', 3) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (8, 'Mit Tomaten und Kokosmilch ablöschen, Hähnchen zurückgeben.', 4) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (8, '20 Minuten köcheln lassen und mit Salz abschmecken.', 5) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (8, pg_temp.seed_ingredient(31), NULL, '600', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (8, pg_temp.seed_ingredient(4), NULL, '2', NULL, NULL, 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (8, pg_temp.seed_ingredient(5), NULL, '2', NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (8, pg_temp.seed_ingredient(30), 'geschält', '20', NULL, 'g', 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (8, pg_temp.seed_ingredient(32), NULL, '2', NULL, 'EL', 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (8, pg_temp.seed_ingredient(3), NULL, '400', NULL, 'g', 5);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (8, pg_temp.seed_ingredient(29), NULL, '400', NULL, 'ml', 6);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (8, pg_temp.seed_ingredient(6), NULL, '2', NULL, 'EL', 7);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (8, pg_temp.seed_ingredient(17), 'nach Geschmack', NULL, NULL, NULL, 8);
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (9, 7, 'Reis', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (9, 'Reis gründlich kalt waschen.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (9, 'In der doppelten Menge Salzwasser nach Packungsangabe garen.', 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (9, pg_temp.seed_ingredient(33), NULL, '300', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (9, pg_temp.seed_ingredient(17), NULL, '1', NULL, 'TL', 1);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (8, (SELECT id FROM users WHERE email = 'user1@example.com'), 'Guacamole', NULL, '15 min', 15, 15, 4, '{Portionen}', ARRAY['Den Kern in die fertige Guacamole legen — so bleibt sie länger grün.']::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_editors (recipe_id, user_id) VALUES (8, (SELECT id FROM users WHERE email = 'user3@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (8, 'Vorspeise', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (8, 'Vegan', 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (8, 'Mexikanisch', 2) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (8, 'Schnell', 3) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (10, 8, NULL, 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (10, 'Avocados halbieren, entkernen und das Fruchtfleisch in eine Schüssel geben.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (10, 'Mit dem Saft der Limette grob zerdrücken.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (10, 'Zwiebel, Tomate und Knoblauch fein würfeln und untermischen.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (10, 'Koriander unterheben und mit Salz abschmecken.', 3) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (10, pg_temp.seed_ingredient(34), 'reif', '3', NULL, NULL, 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (10, pg_temp.seed_ingredient(35), NULL, '1', NULL, NULL, 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (10, pg_temp.seed_ingredient(22), 'klein', '1', NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (10, pg_temp.seed_ingredient(20), NULL, '1', NULL, NULL, 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (10, pg_temp.seed_ingredient(5), NULL, '1', NULL, NULL, 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (10, pg_temp.seed_ingredient(36), 'frisch, gehackt', '2', NULL, 'EL', 5);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (10, pg_temp.seed_ingredient(17), 'nach Geschmack', NULL, NULL, NULL, 6);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (9, (SELECT id FROM users WHERE email = 'user3@example.com'), 'American Pancakes', 'https://example.com/pancakes', '15 min', 15, 25, 12, '{Stück}', ARRAY['Der Teig gelingt am besten, wenn er vor dem Backen kurz ruht.']::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_viewers (recipe_id, user_id) VALUES (9, (SELECT id FROM users WHERE email = 'user1@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (9, 'Frühstück', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (9, 'Backen', 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (9, 'Schnell', 2) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (11, 9, NULL, 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (11, 'Mehl, Zucker, Backpulver und Salz mischen.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (11, 'Eier, Milch und geschmolzene Butter zu einem glatten Teig verrühren.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (11, 'Teig 10 Minuten ruhen lassen.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (11, 'Portionsweise in einer Pfanne bei mittlerer Hitze goldbraun backen.', 3) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (11, 'Mit Ahornsirup servieren.', 4) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (11, pg_temp.seed_ingredient(10), NULL, '250', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (11, pg_temp.seed_ingredient(11), NULL, '2', NULL, 'EL', 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (11, pg_temp.seed_ingredient(15), NULL, '1', NULL, 'Päckchen', 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (11, pg_temp.seed_ingredient(17), NULL, '1', NULL, 'Prise', 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (11, pg_temp.seed_ingredient(13), NULL, '2', NULL, NULL, 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (11, pg_temp.seed_ingredient(14), NULL, '300', NULL, 'ml', 5);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (11, pg_temp.seed_ingredient(12), 'geschmolzen', '30', NULL, 'g', 6);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (11, pg_temp.seed_ingredient(37), 'zum Servieren', NULL, NULL, NULL, 7);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (10, (SELECT id FROM users WHERE email = 'user1@example.com'), 'Caesar Salad', NULL, '25 min', 25, 25, 2, '{Portionen}', ARRAY[]::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (10, 'Salat', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (10, 'Hauptgericht', 1) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (12, 10, 'Salat', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (12, 'Hähnchen salzen und in der Pfanne goldbraun braten, dann in Streifen schneiden.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (12, 'Salat waschen und in mundgerechte Stücke zupfen.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (12, 'Mit Croutons, Hähnchen und gehobeltem Parmesan anrichten.', 2) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (12, pg_temp.seed_ingredient(38), NULL, '1', NULL, NULL, 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (12, pg_temp.seed_ingredient(31), NULL, '300', NULL, 'g', 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (12, pg_temp.seed_ingredient(39), NULL, '50', NULL, 'g', 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (12, pg_temp.seed_ingredient(8), 'gehobelt', '30', NULL, 'g', 3);
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (13, 10, 'Dressing', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (13, 'Knoblauch fein reiben.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (13, 'Alle Zutaten zu einem cremigen Dressing verrühren.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (13, 'Vor dem Servieren über den Salat geben und vermengen.', 2) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (13, pg_temp.seed_ingredient(40), NULL, '3', NULL, 'EL', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (13, pg_temp.seed_ingredient(5), NULL, '1', NULL, NULL, 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (13, pg_temp.seed_ingredient(41), 'Saft einer halben Zitrone', NULL, NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (13, pg_temp.seed_ingredient(42), NULL, '1', NULL, 'TL', 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (13, pg_temp.seed_ingredient(8), 'gerieben', '20', NULL, 'g', 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (13, pg_temp.seed_ingredient(6), NULL, '2', NULL, 'EL', 5);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (11, (SELECT id FROM users WHERE email = 'user2@example.com'), 'Rindergulasch', 'Familienrezept', '30 min + {Kochzeit} 120 min', 30, 150, 6, '{Portionen}', ARRAY['Je länger das Gulasch schmort, desto zarter wird das Fleisch.','Schmeckt aufgewärmt am nächsten Tag noch besser.']::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_editors (recipe_id, user_id) VALUES (11, (SELECT id FROM users WHERE email = 'user1@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (11, 'Hauptgericht', 0) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (14, 11, NULL, 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (14, 'Fleisch trocken tupfen und in Würfel schneiden.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (14, 'Im heißen Öl portionsweise scharf anbraten, dann herausnehmen.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (14, 'Zwiebeln und Knoblauch im Bratfett goldbraun anschwitzen.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (14, 'Tomatenmark und Paprikapulver kurz mitrösten.', 3) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (14, 'Fleisch zurückgeben und mit Rinderbrühe ablöschen.', 4) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (14, 'Zugedeckt ca. 2 Stunden schmoren, Paprika in der letzten halben Stunde zugeben.', 5) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (14, 'Mit Salz abschmecken.', 6) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (14, pg_temp.seed_ingredient(43), NULL, '1', NULL, 'kg', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (14, pg_temp.seed_ingredient(4), NULL, '4', NULL, NULL, 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (14, pg_temp.seed_ingredient(5), NULL, '2', NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (14, pg_temp.seed_ingredient(19), NULL, '2', NULL, NULL, 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (14, pg_temp.seed_ingredient(44), NULL, '2', NULL, 'EL', 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (14, pg_temp.seed_ingredient(7), NULL, '2', NULL, 'EL', 5);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (14, pg_temp.seed_ingredient(45), NULL, '500', NULL, 'ml', 6);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (14, pg_temp.seed_ingredient(6), NULL, '3', NULL, 'EL', 7);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (14, pg_temp.seed_ingredient(17), 'nach Geschmack', NULL, NULL, NULL, 8);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (12, (SELECT id FROM users WHERE email = 'user1@example.com'), 'Cremige Tomatensuppe', NULL, '10 min + {Kochzeit} 20 min', 10, 30, 4, '{Portionen}', ARRAY['Mit frischem Basilikum und einem Schuss Olivenöl servieren.']::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (12, 'Suppe', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (12, 'Vegetarisch', 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (12, 'Schnell', 2) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (15, 12, NULL, 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (15, 'Zwiebel und Knoblauch fein würfeln und in Olivenöl glasig dünsten.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (15, 'Tomatenmark kurz mitrösten.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (15, 'Tomaten und Gemüsebrühe zugeben und 20 Minuten köcheln lassen.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (15, 'Suppe fein pürieren.', 3) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (15, 'Sahne unterrühren und mit Zucker, Salz und Basilikum abschmecken.', 4) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (15, pg_temp.seed_ingredient(3), NULL, '800', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (15, pg_temp.seed_ingredient(4), NULL, '1', NULL, NULL, 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (15, pg_temp.seed_ingredient(5), NULL, '2', NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (15, pg_temp.seed_ingredient(28), NULL, '400', NULL, 'ml', 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (15, pg_temp.seed_ingredient(46), NULL, '100', NULL, 'ml', 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (15, pg_temp.seed_ingredient(7), NULL, '1', NULL, 'EL', 5);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (15, pg_temp.seed_ingredient(6), NULL, '2', NULL, 'EL', 6);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (15, pg_temp.seed_ingredient(11), NULL, '1', NULL, 'Prise', 7);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (15, pg_temp.seed_ingredient(9), 'frisch', NULL, NULL, NULL, 8);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (15, pg_temp.seed_ingredient(17), 'nach Geschmack', NULL, NULL, NULL, 9);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (13, (SELECT id FROM users WHERE email = 'user1@example.com'), 'Gedeckter Apfelkuchen', 'https://example.com/apfelkuchen', '40 min + {Backzeit} 50 min', 40, 90, NULL, '26 cm {Springform}', ARRAY['Vor dem Anschneiden vollständig auskühlen lassen.']::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_viewers (recipe_id, user_id) VALUES (13, (SELECT id FROM users WHERE email = 'user2@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_viewers (recipe_id, user_id) VALUES (13, (SELECT id FROM users WHERE email = 'user3@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (13, 'Backen', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (13, 'Dessert', 1) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (16, 13, 'Mürbeteig', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (16, 'Mehl, Zucker und Salz mischen.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (16, 'Kalte Butter in Stücken und das Ei zugeben.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (16, 'Zügig zu einem glatten Teig verkneten.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (16, 'In Folie gewickelt 30 Minuten kalt stellen.', 3) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (16, pg_temp.seed_ingredient(10), NULL, '300', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (16, pg_temp.seed_ingredient(12), 'kalt', '150', NULL, 'g', 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (16, pg_temp.seed_ingredient(11), NULL, '120', NULL, 'g', 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (16, pg_temp.seed_ingredient(13), NULL, '1', NULL, NULL, 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (16, pg_temp.seed_ingredient(17), NULL, '1', NULL, 'Prise', 4);
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (17, 13, 'Füllung', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (17, 'Äpfel schälen, entkernen und in Spalten schneiden.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (17, 'Mit Zucker, Zimt und Zitronensaft mischen.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (17, 'Zwei Drittel des Teigs in die Form drücken und einen Rand hochziehen.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (17, 'Apfelfüllung einfüllen.', 3) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (17, 'Restlichen Teig ausrollen, als Deckel auflegen und andrücken.', 4) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (17, 'Bei 180 °C ca. 50 Minuten goldbraun backen.', 5) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (17, pg_temp.seed_ingredient(47), NULL, '1', NULL, 'kg', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (17, pg_temp.seed_ingredient(11), NULL, '2', NULL, 'EL', 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (17, pg_temp.seed_ingredient(48), NULL, '1', NULL, 'TL', 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (17, pg_temp.seed_ingredient(41), 'Saft einer halben Zitrone', NULL, NULL, NULL, 3);
INSERT INTO recipes (id, owner_id, name, source, time_display, work_minutes, overall_minutes, size_number, size_text, notes, main_image_id) OVERRIDING SYSTEM VALUE VALUES (14, (SELECT id FROM users WHERE email = 'user3@example.com'), 'Asiatische Gemüsepfanne mit Reis', NULL, '20 min', 20, 20, 3, '{Portionen}', ARRAY['Das Gemüse soll knackig bleiben — nur kurz und heiß braten.']::TEXT[], NULL) ON CONFLICT DO NOTHING;
INSERT INTO recipe_editors (recipe_id, user_id) VALUES (14, (SELECT id FROM users WHERE email = 'user2@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_viewers (recipe_id, user_id) VALUES (14, (SELECT id FROM users WHERE email = 'user1@example.com')) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (14, 'Vegan', 0) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (14, 'Asiatisch', 1) ON CONFLICT DO NOTHING;
INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES (14, 'Schnell', 2) ON CONFLICT DO NOTHING;
INSERT INTO sections (id, recipe_id, name, position) OVERRIDING SYSTEM VALUE VALUES (18, 14, NULL, 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (18, 'Reis nach Packungsangabe garen.', 0) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (18, 'Brokkoli in Röschen teilen, Karotte und Paprika in Streifen schneiden.', 1) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (18, 'Knoblauch und Ingwer fein hacken, Frühlingszwiebeln in Ringe schneiden.', 2) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (18, 'Gemüse in heißem Sesamöl 5–6 Minuten knackig braten.', 3) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (18, 'Knoblauch und Ingwer zugeben und kurz mitbraten.', 4) ON CONFLICT DO NOTHING;
INSERT INTO steps (section_id, text, position) VALUES (18, 'Mit Sojasauce ablöschen und mit dem Reis servieren.', 5) ON CONFLICT DO NOTHING;
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (18, pg_temp.seed_ingredient(33), NULL, '250', NULL, 'g', 0);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (18, pg_temp.seed_ingredient(49), 'klein', '1', NULL, NULL, 1);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (18, pg_temp.seed_ingredient(27), NULL, '2', NULL, NULL, 2);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (18, pg_temp.seed_ingredient(19), NULL, '1', NULL, NULL, 3);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (18, pg_temp.seed_ingredient(52), NULL, '3', NULL, NULL, 4);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (18, pg_temp.seed_ingredient(5), NULL, '2', NULL, NULL, 5);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (18, pg_temp.seed_ingredient(30), 'geschält', '20', NULL, 'g', 6);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (18, pg_temp.seed_ingredient(50), NULL, '4', NULL, 'EL', 7);
INSERT INTO recipe_ingredients (section_id, ingredient_id, text, amount, amount_prefix, unit, position) VALUES (18, pg_temp.seed_ingredient(51), NULL, '2', NULL, 'EL', 8);
SELECT setval(pg_get_serial_sequence('recipes', 'id'), (SELECT MAX(id) FROM recipes) + 1);
SELECT setval(pg_get_serial_sequence('sections', 'id'), (SELECT MAX(id) FROM sections) + 1);
DROP FUNCTION pg_temp.seed_ingredient(INT);
DROP TABLE seed_ingredient_ids;
