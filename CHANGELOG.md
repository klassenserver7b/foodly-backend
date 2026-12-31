# Changelog

Release-Ablauf und Versionsschema: Entscheidung 0009 im FE-Repo (`P1umPudding/Foodly-FE`,
`docs/decisions/0009-releases.md`, dort auch `docs/deployment.md` Abschnitt 6). Die Version steht in `Cargo.toml`
und wird von `GET /api/v1/health` als `version` geliefert.

## Unveröffentlicht

- Migration 039: Die Freitext-Zeit eines Rezepts wird zur ersten Notiz (`Zeit: …`), danach fallen `recipes.time_display`
  und die gespeicherten Nährwerte (`recipes.nutrition`) weg. Rezepte mit übernommener Zeit bekommen ein neues
  `updatedAt`, damit eine ältere Bearbeitung auf `409 STALE_RECIPE` läuft, statt die Notiz zu überschreiben. `time` und
  `nutrition` werden beim Schreiben ignoriert, `nutrition` fehlt in den Antworten, `time` ist dort für ältere Apps immer
  `null` (Foodly-FE #968).
- Migration 040: Die alten Betreiber-Symbole sind entfernt. Aus `Name~svg:<hash>` wird `Name`, Rezepte und Texte behalten
  den Tag, die alte ID bleibt als Alias. `GET /tags/:id/icon` gibt es nicht mehr, `svg` ist in den Antworten für ältere
  Apps immer `null`, `GET /tags` listet nur noch Tags auf sichtbaren Rezepten (Foodly-FE #969).
- **Zurück auf eine ältere Version geht nur mit einem Backup von vor dem Update.**

## 0.8.1 — 25.12.2026

- `GET /public/invites/{token}` liefert bei Einladungen zu einer Kategorie deren Farbe (`color`, `colorLight`,
  `colorDark`), bei Rezepten `null` (Foodly-FE #949).

## 0.8.0 — 25.12.2026

- Migration 036: Kategorien lassen sich mit Personen und Gruppen teilen, ihre Rezepte sind dann für alle Beteiligten
  sichtbar. `GET /categories?include=shared`, `/categories/{id}/members…` und `/groups…`, `PUT /categories/{id}/owner`,
  `categoryShare` am Rezept, `GET /recipes/{id}/access` (Foodly-FE #870, #871).
- Migration 037: Einladungslinks und öffentliche Links für Kategorien: `/categories/{id}/invites`,
  `/categories/{id}/public-links`, `GET /public/categories/{token}` (Foodly-FE #872).
- `PUT/DELETE /categories/{id}/recipes/{recipeId}`: Rezepte einzeln in Kategorien legen und entfernen, auch als
  Bearbeiter. Höchstens 500 Rezepte je Kategorie (Foodly-FE #884).
- Migration 038: Jeder Essensplan hat eigene Slots statt fester drei Mahlzeiten (`GET /meal-plan/slots`, `slotId` am
  Eintrag). Bestehende Pläne bekommen Frühstück, Mittag und Abend, `meal` bleibt für ältere Apps (Foodly-FE #841).
- Slots anlegen, ändern, sortieren und löschen: `POST/PATCH/DELETE /meal-plan/slots…`, `PUT /meal-plan/slots/order`
  (Foodly-FE #842).
- `POST /meal-plan/copy` kopiert mit `target` und `assignments` auch in einen anderen Plan (Foodly-FE #843).

## 0.7.0 — 25.12.2026

- Migration 035: Einkaufslisten merken sich die Menge pro Rezept, und ein Rezept lässt sich wieder von der Liste nehmen
  (Foodly-FE #886).
- Die öffentliche Rezeptansicht liefert die Mehrzahl der Zutaten aus dem Katalog (Foodly-FE #896).
- Tests räumen ihre Datenbanken selbst auf (Foodly-FE #928).

## 0.6.0 — 25.12.2026

- Migration 033: Einladungslinks zu Rezepten mit Rolle, Ablauf und Begrenzung: `GET/POST /recipes/{id}/invites`,
  `DELETE /recipes/{id}/invites/{inviteId}`, `GET /public/invites/{token}`, `POST /invites/{token}/accept`
  (Foodly-FE #868).
- `POST /recipes/from-public-link` speichert ein öffentlich geteiltes Rezept als eigene Kopie (Foodly-FE #869).
- Migration 034: Einkaufslisten haben eine eigene Kategorien-Reihenfolge (`categoryOrder`,
  `PUT /shopping-lists/{id}/category-order`) und merken sich pro Zutat eine andere Kategorie (`category` im `PATCH`
  eines Artikels, `defaultCategory` in der Antwort) (Foodly-FE #856).

## 0.5.1 — 20.12.2026

- Migration 032: alte SVG-Tags werden zu Varianten `Name~svg:<hash>`, die alten IDs bleiben als Aliase für Speichern
  und Text-Tokens gültig; CLI `tag-icon` entfernt (Foodly-FE #764).

## 0.5.0 — 19.12.2026

- Migration 030: `{…}`-Tags in Rezepttexten folgen den gespeicherten Tag-IDs, auch bei jedem Speichern
  (Foodly-FE #762).
- Migration 031: Tags sind Varianten aus Name und Symbol, ID `Name` bzw. `Name~ref`, werden beim Speichern eines
  Rezepts angelegt; `GET /tags` liefert `name` und `icon` und sucht im Namen (Foodly-FE #763).
- Deploy: volles Backup vor jedem Auto-Update, kein Deploy, wenn es fehlschlägt (#46).
- Deploy: Docker-Build-Cache und dangling Images nach jedem erfolgreichen Auto-Update aufräumen (Foodly-FE #779).

## 0.4.1 — 18.12.2026

- `GET /api/v1/health` liefert zusätzlich `version` (Foodly-FE #735).

## 0.4.0 — 17.12.2026

Erster Eintrag. Frühere Releases sind nur als Titel der Release-Commits auf `production` festgehalten.
