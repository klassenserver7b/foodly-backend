//! REST API endpoints for catalog resources (tags and ingredients).

use crate::models::catalog::{CatalogResponse, Ingredient, NutritionPer100g, Tag, UnitWeight};
use crate::services::storage;
use crate::{AppState, error::AppError};
use axum::{
    Json, Router,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::{BigInt, Bool, Double, Nullable, Text};
use diesel_async::RunQueryDsl;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

use crate::schema::{ingredient_aliases, tags};

/// Configures and returns the Axum router for tags.
pub fn tags_router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_tags))
        // Icons are maintained with the `tag-icon` CLI, not over the API.
        .route("/{id}/icon", get(get_tag_icon))
}

/// Configures and returns the Axum router for ingredients.
pub fn ingredients_router() -> Router<AppState> {
    Router::new().route("/", get(list_ingredients))
}

#[derive(Deserialize)]
struct TagListQuery {
    sort: Option<String>,
}

#[derive(QueryableByName)]
struct TagRow {
    #[diesel(sql_type = Text)]
    id: String,
    #[diesel(sql_type = Nullable<Text>)]
    svg: Option<String>,
    #[diesel(sql_type = BigInt)]
    recipe_count: i64,
    #[diesel(sql_type = BigInt)]
    own_count: i64,
}

/// Curated tags (with an icon) and tags on recipes the user can see as owner,
/// editor or viewer, so tags of other people's private recipes never show.
/// Ordered by name, or with `sort=usage` by own use, then all visible use.
async fn list_tags(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Query(query): Query<TagListQuery>,
) -> Result<Json<CatalogResponse<Tag>>, AppError> {
    let order = match query.sort.as_deref() {
        None | Some("name") => "t.id",
        Some("usage") => "own_count DESC, recipe_count DESC, t.id",
        Some(other) => {
            return Err(AppError::Unprocessable(format!(
                "sort must be one of name, usage (got {other:?})"
            )));
        }
    };
    let mut conn = state.pool.get().await?;

    let rows = diesel::sql_query(format!(
        "SELECT t.id, t.svg, \
                count(r.id) AS recipe_count, \
                count(r.id) FILTER (WHERE r.owner_id = $1) AS own_count \
         FROM tags t \
         LEFT JOIN recipe_tags rt ON rt.tag_id = t.id \
         LEFT JOIN recipes r ON r.id = rt.recipe_id AND EXISTS ( \
             SELECT 1 FROM recipe_access a WHERE a.recipe_id = r.id AND a.user_id = $1) \
         GROUP BY t.id, t.svg \
         HAVING t.svg IS NOT NULL OR count(r.id) > 0 \
         ORDER BY {order}"
    ))
    .bind::<BigInt, _>(user_id)
    .load::<TagRow>(&mut conn)
    .await?;

    let data = rows
        .into_iter()
        .map(|row| Tag {
            id: row.id,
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

/// The whole catalog, unpaginated (a few hundred entries), with an `ETag` over
/// the response body: a matching `If-None-Match` gets `304 Not Modified`.
async fn list_ingredients(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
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

    let body =
        serde_json::to_vec(&CatalogResponse { data }).map_err(|e| AppError::Internal(e.into()))?;
    let etag = format!("\"{}\"", hex::encode(Sha256::digest(&body)));

    let mut response = if if_none_match_hits(&headers, &etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let mut response = body.into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        response
    };
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::ETAG,
        HeaderValue::from_str(&etag).map_err(|e| AppError::Internal(e.into()))?,
    );
    // The browser may keep the catalog but must revalidate it on each use;
    // `private` because the endpoint needs a login.
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    Ok(response)
}

/// Whether `If-None-Match` lists `etag` (weak comparison, as RFC 9110 asks for
/// `If-None-Match`) or is `*`.
fn if_none_match_hits(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

async fn get_tag_icon(
    State(state): State<AppState>,
    Path(tag_id): Path<String>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;

    let tag = tags::table
        .find(tag_id)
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
