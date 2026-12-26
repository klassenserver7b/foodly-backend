//! Ingredient analysis for admins (Foodly-FE #703, part of #529): how often
//! free-text ingredient lines and catalog entries are used, over all recipes
//! of all users. Only aggregates leave the server: no recipe ids, titles,
//! users or amounts. Mounted under `/admin`, so non-admins get 403
//! `ADMIN_ONLY`.
use axum::{Json, extract::State};
use diesel::QueryableByName;
use diesel::sql_types::{Array, BigInt, Nullable, Text};
use diesel_async::RunQueryDsl;
use serde::Serialize;

use crate::{AppState, error::AppError};

/// A group of free-text lines with the same `key`.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminIngredientText {
    /// `lower(regexp_replace(btrim(text), '\s+', ' ', 'g'))`, computed in SQL
    /// only; the FE passes it on unchanged and the catalog migrations match
    /// on the same expression, so JS and Postgres lowercasing cannot differ.
    pub key: String,
    /// The most frequent spelling (trimmed, spaces collapsed); ties by byte
    /// order, so uppercase first.
    pub text: String,
    pub lines: i64,
    /// Distinct recipes among the lines.
    pub recipes: i64,
    /// The three most used units (by lines), `null` = no unit.
    pub units: Vec<AdminUnitCount>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct AdminUnitCount {
    pub unit: Option<String>,
    pub lines: i64,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminIngredientUsage {
    pub ingredient_id: i64,
    pub lines: i64,
    pub recipes: i64,
}

#[derive(Debug, Serialize)]
pub struct AdminList<T> {
    pub data: Vec<T>,
}

#[derive(QueryableByName)]
struct TextRow {
    #[diesel(sql_type = Text)]
    key: String,
    #[diesel(sql_type = Text)]
    text: String,
    #[diesel(sql_type = BigInt)]
    lines: i64,
    #[diesel(sql_type = BigInt)]
    recipes: i64,
    #[diesel(sql_type = Array<Nullable<Text>>)]
    units: Vec<Option<String>>,
    #[diesel(sql_type = Array<BigInt>)]
    unit_lines: Vec<i64>,
}

/// `GET /admin/ingredient-texts`: free-text lines (no catalog link, text not
/// blank) grouped by `key`, sorted by `lines` desc, then `key`.
pub async fn ingredient_texts(
    State(state): State<AppState>,
) -> Result<Json<AdminList<AdminIngredientText>>, AppError> {
    let mut conn = state.pool.get().await?;
    let rows: Vec<TextRow> = diesel::sql_query(
        r#"WITH line AS (
              SELECT s.recipe_id,
                     regexp_replace(btrim(ri.text), '\s+', ' ', 'g') AS spelling,
                     lower(regexp_replace(btrim(ri.text), '\s+', ' ', 'g')) AS key,
                     NULLIF(regexp_replace(lower(btrim(ri.unit)), '\.$', ''), '') AS unit
              FROM recipe_ingredients ri
              JOIN sections s ON s.id = ri.section_id
              WHERE ri.ingredient_id IS NULL AND ri.text IS NOT NULL AND btrim(ri.text) <> ''
          ),
          totals AS (
              SELECT key, count(*) AS lines, count(DISTINCT recipe_id) AS recipes
              FROM line GROUP BY key
          ),
          spelling AS (
              SELECT DISTINCT ON (key) key, spelling
              FROM (SELECT key, spelling, count(*) AS n FROM line GROUP BY key, spelling) x
              -- Ties differ only in case; byte order (uppercase first) keeps it independent of
              -- the database collation.
              ORDER BY key, n DESC, spelling COLLATE "C"
          ),
          unit AS (
              SELECT key, unit, n,
                     row_number() OVER (PARTITION BY key ORDER BY n DESC, unit NULLS LAST) AS rank
              FROM (SELECT key, unit, count(*) AS n FROM line GROUP BY key, unit) x
          )
          SELECT t.key, sp.spelling AS text, t.lines, t.recipes,
                 array_agg(u.unit ORDER BY u.rank) AS units,
                 array_agg(u.n ORDER BY u.rank) AS unit_lines
          FROM totals t
          JOIN spelling sp ON sp.key = t.key
          JOIN unit u ON u.key = t.key AND u.rank <= 3
          GROUP BY t.key, sp.spelling, t.lines, t.recipes
          ORDER BY t.lines DESC, t.key"#,
    )
    .load(&mut conn)
    .await?;
    let data = rows
        .into_iter()
        .map(|r| AdminIngredientText {
            key: r.key,
            text: r.text,
            lines: r.lines,
            recipes: r.recipes,
            units: r
                .units
                .into_iter()
                .zip(r.unit_lines)
                .map(|(unit, lines)| AdminUnitCount { unit, lines })
                .collect(),
        })
        .collect();
    Ok(Json(AdminList { data }))
}

#[derive(QueryableByName)]
struct UsageRow {
    #[diesel(sql_type = BigInt)]
    ingredient_id: i64,
    #[diesel(sql_type = BigInt)]
    lines: i64,
    #[diesel(sql_type = BigInt)]
    recipes: i64,
}

/// `GET /admin/ingredient-usage`: lines and distinct recipes per linked
/// catalog entry, only entries in use, sorted by `ingredientId`.
pub async fn ingredient_usage(
    State(state): State<AppState>,
) -> Result<Json<AdminList<AdminIngredientUsage>>, AppError> {
    let mut conn = state.pool.get().await?;
    let rows: Vec<UsageRow> = diesel::sql_query(
        "SELECT ri.ingredient_id, count(*) AS lines, count(DISTINCT s.recipe_id) AS recipes
         FROM recipe_ingredients ri
         JOIN sections s ON s.id = ri.section_id
         WHERE ri.ingredient_id IS NOT NULL
         GROUP BY ri.ingredient_id
         ORDER BY ri.ingredient_id",
    )
    .load(&mut conn)
    .await?;
    let data = rows
        .into_iter()
        .map(|r| AdminIngredientUsage {
            ingredient_id: r.ingredient_id,
            lines: r.lines,
            recipes: r.recipes,
        })
        .collect();
    Ok(Json(AdminList { data }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire shape is exactly the spec's: no further fields can leak.
    #[test]
    fn serialized_fields() {
        let text = AdminIngredientText {
            key: "zwiebel".into(),
            text: "Zwiebel".into(),
            lines: 3,
            recipes: 2,
            units: vec![AdminUnitCount {
                unit: None,
                lines: 3,
            }],
        };
        assert_eq!(
            serde_json::to_value(&text).unwrap(),
            serde_json::json!({
                "key": "zwiebel", "text": "Zwiebel", "lines": 3, "recipes": 2,
                "units": [{ "unit": null, "lines": 3 }]
            })
        );
        let usage = AdminIngredientUsage {
            ingredient_id: 7,
            lines: 4,
            recipes: 1,
        };
        assert_eq!(
            serde_json::to_value(&usage).unwrap(),
            serde_json::json!({ "ingredientId": 7, "lines": 4, "recipes": 1 })
        );
    }
}
