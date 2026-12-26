//! REST API endpoints for catalog resources (tags and ingredients).

use crate::models::catalog::{CatalogResponse, Ingredient, NutritionPer100g, Tag, UnitWeight};
use crate::services::storage;
use crate::services::validation::normalize_tag;
use crate::{AppState, error::AppError};
use axum::{
    Json, Router,
    extract::{Extension, Path, Query, State},
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
    routing::get,
};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::{BigInt, Bool, Double, Nullable, Text};
use diesel_async::RunQueryDsl;
use serde::Deserialize;
use std::collections::HashMap;

use crate::schema::{ingredient_aliases, tag_aliases, tags};

/// Configures and returns the Axum router for tags.
pub fn tags_router() -> Router<AppState> {
    Router::new()
        .route(
            "/",
            get(list_tags).layer(axum::middleware::from_fn(
                crate::api::rest::etag::conditional_get,
            )),
        )
        // Only the operator SVGs of `svg:` variants (#764); there is no upload.
        .route("/{id}/icon", get(get_tag_icon))
}

/// Configures and returns the Axum router for ingredients.
pub fn ingredients_router() -> Router<AppState> {
    Router::new().route(
        "/",
        get(list_ingredients).layer(axum::middleware::from_fn(
            crate::api::rest::etag::conditional_get,
        )),
    )
}

#[derive(Deserialize)]
struct TagListQuery {
    sort: Option<String>,
    q: Option<String>,
    limit: Option<i64>,
}

/// Results of `GET /tags?q=` by default and at most.
pub const TAG_SEARCH_DEFAULT_LIMIT: i64 = 10;
pub const TAG_SEARCH_MAX_LIMIT: i64 = 50;

#[derive(QueryableByName)]
struct TagRow {
    #[diesel(sql_type = Text)]
    id: String,
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Nullable<Text>)]
    icon: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    svg: Option<String>,
    #[diesel(sql_type = BigInt)]
    recipe_count: i64,
    #[diesel(sql_type = BigInt)]
    own_count: i64,
}

/// Without `q`: tags with an operator SVG and tags on recipes the user can
/// see, as before #694, so the list stays small. With `q`: a search over the
/// names of all used tags of all users (Foodly-FE #694, option A), every
/// variant (#763) on its own, never over the icon ref; prefix matches first,
/// then by use. Either way the numbers are global like hashtags: `recipeCount`
/// counts all recipes with the tag, whoever can see them, `ownCount` the
/// user's own. Only names and numbers are shown, never which recipes.
async fn list_tags(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Query(query): Query<TagListQuery>,
) -> Result<Json<CatalogResponse<Tag>>, AppError> {
    let search = query
        .q
        .as_deref()
        .map(normalize_tag)
        .filter(|q| !q.is_empty());
    // `limit` belongs to the search, `sort` to the plain list; each is only
    // checked where it applies.
    let limit = query.limit.unwrap_or(TAG_SEARCH_DEFAULT_LIMIT);
    if search.is_some() && !(1..=TAG_SEARCH_MAX_LIMIT).contains(&limit) {
        return Err(AppError::Unprocessable(format!(
            "limit must be between 1 and {TAG_SEARCH_MAX_LIMIT}"
        )));
    }
    let order = match query.sort.as_deref() {
        None | Some("name") => "t.id",
        Some("usage") => "own_count DESC, recipe_count DESC, t.id",
        Some(_) if search.is_some() => "t.id",
        Some(other) => {
            return Err(AppError::Unprocessable(format!(
                "sort must be one of name, usage (got {other:?})"
            )));
        }
    };
    let mut conn = state.pool.get().await?;

    // Counts over all recipes; `visible_count` only decides what the plain list shows.
    // `IN` evaluates `recipe_access` once for the user, `EXISTS` would once per recipe.
    let counts = "SELECT t.id, t.name, t.icon, t.svg, \
                count(r.id) AS recipe_count, \
                count(r.id) FILTER (WHERE r.owner_id = $1) AS own_count, \
                count(r.id) FILTER (WHERE r.id IN ( \
                    SELECT a.recipe_id FROM recipe_access a WHERE a.user_id = $1) \
                ) AS visible_count \
         FROM tags t \
         LEFT JOIN recipe_tags rt ON rt.tag_id = t.id \
         LEFT JOIN recipes r ON r.id = rt.recipe_id \
         GROUP BY t.id, t.name, t.icon, t.svg";
    let rows = if let Some(search) = search {
        // The same normalization as `normalize_tag`, so legacy spellings like
        // "Low  Carb" are found by "low c". Only the name: "fluent" finds no icon.
        diesel::sql_query(format!(
            "SELECT id, name, icon, svg, recipe_count, own_count FROM ( \
                 SELECT c.*, lower(regexp_replace(btrim(regexp_replace(btrim(c.name), '^#', '')), '\\s+', ' ', 'g')) AS n \
                 FROM ({counts}) c \
                 WHERE c.recipe_count > 0 \
             ) m \
             WHERE strpos(m.n, lower($2)) > 0 \
             ORDER BY strpos(m.n, lower($2)) = 1 DESC, recipe_count DESC, id \
             LIMIT $3"
        ))
        .bind::<BigInt, _>(user_id)
        .bind::<Text, _>(search)
        .bind::<BigInt, _>(limit)
        .load::<TagRow>(&mut conn)
        .await?
    } else {
        diesel::sql_query(format!(
            "SELECT id, name, icon, svg, recipe_count, own_count FROM ({counts}) t \
             WHERE t.svg IS NOT NULL OR t.visible_count > 0 \
             ORDER BY {order}"
        ))
        .bind::<BigInt, _>(user_id)
        .load::<TagRow>(&mut conn)
        .await?
    };

    let data = rows
        .into_iter()
        .map(|row| Tag {
            id: row.id,
            name: row.name,
            icon: row.icon,
            svg: row.svg,
            recipe_count: row.recipe_count,
            own_count: row.own_count,
        })
        .collect();

    Ok(Json(CatalogResponse { data }))
}

/// Row of the raw catalog query. NUMERIC columns are cast to `float8` in SQL
/// because diesel's `Numeric` needs the `bigdecimal` crate.
#[derive(QueryableByName)]
struct IngredientRow {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Nullable<Text>)]
    name_plural: Option<String>,
    #[diesel(sql_type = Nullable<Bool>)]
    weight_plural: Option<bool>,
    #[diesel(sql_type = Text)]
    category: String,
    #[diesel(sql_type = Nullable<Double>)]
    density_g_per_ml: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    piece_weight_g: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    kcal_100g: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    fat_100g: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    saturated_fat_100g: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    carbs_100g: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    sugar_100g: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    protein_100g: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    fiber_100g: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    salt_100g: Option<f64>,
    #[diesel(sql_type = Nullable<Text>)]
    nutrition_source: Option<String>,
}

#[derive(QueryableByName)]
struct UnitWeightRow {
    #[diesel(sql_type = BigInt)]
    ingredient_id: i64,
    #[diesel(sql_type = Text)]
    unit: String,
    #[diesel(sql_type = Double)]
    grams: f64,
}

/// The whole catalog, unpaginated (a few hundred entries). The route's
/// [`conditional_get`](crate::api::rest::etag::conditional_get) layer adds the
/// `ETag` and answers `304 Not Modified`.
async fn list_ingredients(
    State(state): State<AppState>,
) -> Result<Json<CatalogResponse<Ingredient>>, AppError> {
    let mut conn = state.pool.get().await?;

    let rows = diesel::sql_query(
        "SELECT id, name, name_plural, weight_plural, category, \
                density_g_per_ml::float8 AS density_g_per_ml, \
                piece_weight_g::float8 AS piece_weight_g, \
                kcal_100g::float8 AS kcal_100g, fat_100g::float8 AS fat_100g, \
                saturated_fat_100g::float8 AS saturated_fat_100g, \
                carbs_100g::float8 AS carbs_100g, sugar_100g::float8 AS sugar_100g, \
                protein_100g::float8 AS protein_100g, fiber_100g::float8 AS fiber_100g, \
                salt_100g::float8 AS salt_100g, nutrition_source \
         FROM ingredients ORDER BY id",
    )
    .load::<IngredientRow>(&mut conn)
    .await?;

    let aliases = ingredient_aliases::table
        .select((ingredient_aliases::ingredient_id, ingredient_aliases::alias))
        .order((ingredient_aliases::ingredient_id, ingredient_aliases::id))
        .load::<(i64, String)>(&mut conn)
        .await?;

    let unit_weights = diesel::sql_query(
        "SELECT ingredient_id, unit, grams::float8 AS grams \
         FROM ingredient_unit_weights ORDER BY ingredient_id, unit",
    )
    .load::<UnitWeightRow>(&mut conn)
    .await?;

    let mut aliases_by_id: HashMap<i64, Vec<String>> = HashMap::new();
    for (ingredient_id, alias) in aliases {
        aliases_by_id.entry(ingredient_id).or_default().push(alias);
    }
    let mut weights_by_id: HashMap<i64, Vec<UnitWeight>> = HashMap::new();
    for row in unit_weights {
        weights_by_id
            .entry(row.ingredient_id)
            .or_default()
            .push(UnitWeight {
                unit: row.unit,
                grams: row.grams,
            });
    }

    let data = rows
        .into_iter()
        .map(|row| Ingredient {
            id: row.id,
            aliases: aliases_by_id.remove(&row.id).unwrap_or_default(),
            unit_weights: weights_by_id.remove(&row.id).unwrap_or_default(),
            name: row.name,
            plural: row.name_plural,
            weight_plural: row.weight_plural,
            category: row.category,
            density_g_per_ml: row.density_g_per_ml,
            piece_weight_g: row.piece_weight_g,
            nutrition_per_100g: NutritionPer100g {
                kcal: row.kcal_100g,
                fat: row.fat_100g,
                saturated_fat: row.saturated_fat_100g,
                carbs: row.carbs_100g,
                sugar: row.sugar_100g,
                protein: row.protein_100g,
                fiber: row.fiber_100g,
                salt: row.salt_100g,
            }
            .known(),
            nutrition_source: row.nutrition_source,
        })
        .collect();

    Ok(Json(CatalogResponse { data }))
}

async fn get_tag_icon(
    State(state): State<AppState>,
    Path(tag_id): Path<String>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;

    // Old clients still ask by the old id of a renamed tag (#764).
    let alias = tag_aliases::table
        .find(crate::services::tag_tokens::tag_token_key(&tag_id))
        .select(tag_aliases::new_id);
    let tag = tags::table
        .filter(tags::id.eq(&tag_id).or(tags::id.eq_any(alias)))
        .order(tags::id.eq(&tag_id).desc())
        .select(tags::svg)
        .first::<Option<String>>(&mut conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("Tag not found".to_string()))?;

    let hash = tag.ok_or_else(|| AppError::NotFound("Tag has no icon".to_string()))?;
    let bytes = storage::read_image(&state.image_storage_path, &hash)
        .await
        .map_err(|_| AppError::NotFound("Icon file not found".to_string()))?;

    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    super::images::insert_no_script_headers(headers);

    Ok(response)
}
