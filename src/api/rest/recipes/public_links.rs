//! Public read-only recipe links (Foodly-FE #515).
//!
//! `GET/POST /recipes/{id}/public-links` and `DELETE
//! /recipes/{id}/public-links/{linkId}`: owner and editors (effective role,
//! also through a group) list, create and revoke them; viewers get 403.
//! Links belong to the recipe, not to their creator.
//! `GET /public/recipes/{token}` (no auth): the current recipe content.
//! `POST /recipes/from-public-link`: that content as a recipe of the caller.
use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderValue, StatusCode, header},
    response::Response,
    routing::get,
};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use rand::rngs::SysRng;
use rand::{RngExt, TryRng, rng};
use tower_governor::GovernorLayer;
use tower_governor::governor::GovernorConfigBuilder;

use super::{PaginatedResponse, helpers, share_invites};
use crate::models::public_link::{
    CopyFromPublicLink, CreatePublicLink, PublicAuthor, PublicIngredientRef, PublicLink,
    PublicRecipe,
};
use crate::models::recipe::{IngredientRef, Recipe, RecipeIngredient, Section};
use crate::schema::{ingredients, recipe_public_links, recipes, users};
use crate::{
    AppState, RateLimitMode, SecureClientIpKeyExtractor, error::AppError, governor_error_response,
};

/// Most active (not revoked, not expired) links a recipe may have.
pub const MAX_ACTIVE_LINKS: i64 = 20;

/// Public reads per client IP: a burst of this many, then one per second
/// (60 per minute sustained).
pub const PUBLIC_RATE_LIMIT_BURST: u32 = 30;

type LinkRow = (
    i64,
    String,
    DateTime<Utc>,
    Option<i64>,
    Option<DateTime<Utc>>,
);

fn to_link((id, token, created_at, created_by, expires_at): LinkRow) -> PublicLink {
    PublicLink {
        id,
        token,
        created_at: created_at.to_rfc3339(),
        created_by,
        expires_at: expires_at.map(|t| t.to_rfc3339()),
    }
}

/// 32 random bytes, base64url without padding (43 characters).
pub(super) fn generate_token() -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bytes = [0u8; 32];
    if SysRng.try_fill_bytes(&mut bytes).is_err() {
        rng().fill(&mut bytes);
    }
    let mut out = String::with_capacity(43);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    out
}

/// `expiresAt`: absent or `null` = never; otherwise an RFC 3339 timestamp in
/// the future, else 400.
pub(super) fn parse_expires_at(
    raw: Option<&serde_json::Value>,
) -> Result<Option<DateTime<Utc>>, AppError> {
    let bad = |msg: String| AppError::Coded(StatusCode::BAD_REQUEST, "BAD_REQUEST", msg);
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let ts = raw
        .as_str()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|ts| ts.with_timezone(&Utc))
        .ok_or_else(|| {
            bad(format!(
                "expiresAt is not an RFC 3339 timestamp (got {raw})"
            ))
        })?;
    if ts <= Utc::now() {
        return Err(bad("expiresAt must be in the future".into()));
    }
    Ok(Some(ts))
}

/// 410 `LINK_GONE` for a revoked or expired link.
pub(super) fn check_link_active(
    expires_at: Option<DateTime<Utc>>,
    revoked_at: Option<DateTime<Utc>>,
) -> Result<(), AppError> {
    if revoked_at.is_some() || expires_at.is_some_and(|t| t <= Utc::now()) {
        return Err(AppError::Coded(
            StatusCode::GONE,
            "LINK_GONE",
            "This link was revoked or has expired".into(),
        ));
    }
    Ok(())
}

pub(super) async fn list_links(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(r_id): Path<i64>,
) -> Result<Json<PaginatedResponse<PublicLink>>, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_edit(r_id, u_id, &mut conn).await?;

    let now = Utc::now();
    let data = recipe_public_links::table
        .filter(recipe_public_links::recipe_id.eq(r_id))
        .filter(recipe_public_links::revoked_at.is_null())
        .filter(
            recipe_public_links::expires_at
                .is_null()
                .or(recipe_public_links::expires_at.gt(now)),
        )
        .order((
            recipe_public_links::created_at.desc(),
            recipe_public_links::id.desc(),
        ))
        .select((
            recipe_public_links::id,
            recipe_public_links::token,
            recipe_public_links::created_at,
            recipe_public_links::created_by,
            recipe_public_links::expires_at,
        ))
        .load::<LinkRow>(&mut conn)
        .await?
        .into_iter()
        .map(to_link)
        .collect();
    Ok(Json(PaginatedResponse {
        data,
        cursor: None,
        total: None,
    }))
}

pub(super) async fn create_link(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Json(payload): Json<CreatePublicLink>,
) -> Result<(StatusCode, Json<PublicLink>), AppError> {
    let mut conn = state.pool.get().await?;

    let link = conn
        .transaction::<_, AppError, _>(async move |conn| {
            helpers::check_can_edit(r_id, u_id, conn).await?;
            let expires_at = parse_expires_at(payload.expires_at.as_ref())?;

            // Serializes concurrent creates on this recipe, so the cap holds.
            recipes::table
                .filter(recipes::id.eq(r_id))
                .select(recipes::id)
                .for_no_key_update()
                .first::<i64>(conn)
                .await?;
            let now = Utc::now();
            let active: i64 = recipe_public_links::table
                .filter(recipe_public_links::recipe_id.eq(r_id))
                .filter(recipe_public_links::revoked_at.is_null())
                .filter(
                    recipe_public_links::expires_at
                        .is_null()
                        .or(recipe_public_links::expires_at.gt(now)),
                )
                .count()
                .get_result(conn)
                .await?;
            if active >= MAX_ACTIVE_LINKS {
                return Err(AppError::Conflict(format!(
                    "a recipe has at most {MAX_ACTIVE_LINKS} active public links"
                )));
            }

            let row: LinkRow = diesel::insert_into(recipe_public_links::table)
                .values((
                    recipe_public_links::recipe_id.eq(r_id),
                    recipe_public_links::token.eq(generate_token()),
                    recipe_public_links::created_by.eq(u_id),
                    recipe_public_links::expires_at.eq(expires_at),
                ))
                .returning((
                    recipe_public_links::id,
                    recipe_public_links::token,
                    recipe_public_links::created_at,
                    recipe_public_links::created_by,
                    recipe_public_links::expires_at,
                ))
                .get_result(conn)
                .await?;
            Ok(to_link(row))
        })
        .await?;
    Ok((StatusCode::CREATED, Json(link)))
}

/// Revokes a link of the recipe. Revoking it again (or an expired link)
/// answers 204 too; a link of another recipe or an unknown id is 404.
pub(super) async fn revoke_link(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((r_id, link_id)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_edit(r_id, u_id, &mut conn).await?;

    let found = diesel::update(
        recipe_public_links::table
            .filter(recipe_public_links::id.eq(link_id))
            .filter(recipe_public_links::recipe_id.eq(r_id)),
    )
    .set(recipe_public_links::revoked_at.eq(diesel::dsl::sql::<
        diesel::sql_types::Nullable<diesel::sql_types::Timestamptz>,
    >("COALESCE(revoked_at, now())")))
    .execute(&mut conn)
    .await?;
    if found == 0 {
        return Err(AppError::NotFound("Public link not found".into()));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The recipe id behind `token`: 404 for an unknown token (also after the recipe
/// was deleted, which deletes its links), 410 for a revoked or expired one.
async fn resolve_link(token: &str, conn: &mut AsyncPgConnection) -> Result<i64, AppError> {
    let (r_id, expires_at, revoked_at): (i64, Option<DateTime<Utc>>, Option<DateTime<Utc>>) =
        recipe_public_links::table
            .filter(recipe_public_links::token.eq(token))
            .select((
                recipe_public_links::recipe_id,
                recipe_public_links::expires_at,
                recipe_public_links::revoked_at,
            ))
            .first(conn)
            .await
            .optional()?
            .ok_or_else(|| AppError::NotFound("Public link not found".into()))?;
    check_link_active(expires_at, revoked_at)?;
    Ok(r_id)
}

async fn get_public_recipe(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<PublicRecipe>, AppError> {
    let mut conn = state.pool.get().await?;
    let r_id = resolve_link(&token, &mut conn).await?;
    Ok(Json(load_public_recipe(r_id, &mut conn).await?))
}

/// `POST /recipes/from-public-link`: saves the publicly shared recipe as the
/// caller's own (Foodly-FE #869). The link stands in for read access; the
/// caller gets no access to the original.
pub(super) async fn copy_from_link(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Json(payload): Json<CopyFromPublicLink>,
) -> Result<Json<Recipe>, AppError> {
    let mut conn = state.pool.get().await?;
    let r_id = resolve_link(&payload.recipe_token, &mut conn).await?;
    let original = load_public_recipe(r_id, &mut conn).await?;
    drop(conn);
    let copy = helpers::create_public_recipe_copy(original);
    super::insert_recipe(state, u_id, copy, Some(r_id)).await
}

/// The recipe as the public view shows it. The caller has checked the link.
async fn load_public_recipe(
    r_id: i64,
    conn: &mut AsyncPgConnection,
) -> Result<PublicRecipe, AppError> {
    #[allow(clippy::type_complexity)]
    let (
        (
            name,
            source,
            time,
            work_minutes,
            overall_minutes,
            size_number,
            size_text,
            size_note,
            notes,
            main_image_id,
            updated_at,
            nutrition,
        ),
        author,
    ): (
        (
            String,
            Option<String>,
            Option<String>,
            Option<i32>,
            Option<i32>,
            Option<f64>,
            Option<String>,
            Option<String>,
            Vec<Option<String>>,
            Option<i64>,
            DateTime<Utc>,
            Option<serde_json::Value>,
        ),
        String,
    ) = recipes::table
        .inner_join(users::table.on(users::id.eq(recipes::owner_id)))
        .filter(recipes::id.eq(r_id))
        .select((
            (
                recipes::name,
                recipes::source,
                recipes::time_display,
                recipes::work_minutes,
                recipes::overall_minutes,
                helpers::size_number_f64(),
                recipes::size_text,
                recipes::size_note,
                recipes::notes,
                recipes::main_image_id,
                recipes::updated_at,
                recipes::nutrition,
            ),
            users::name,
        ))
        .first(conn)
        .await?;

    let tags = helpers::fetch_tags(r_id, conn).await?;
    let (main_image, images) = helpers::fetch_images(r_id, main_image_id, conn).await?;
    let sections = helpers::fetch_sections(r_id, conn).await?;
    let sections = with_plurals(sections, conn).await?;

    Ok(PublicRecipe {
        name,
        author: PublicAuthor {
            display_name: author,
        },
        tags,
        source,
        time,
        work_minutes,
        overall_minutes,
        size_number,
        size_text,
        size_note,
        notes: notes.into_iter().flatten().collect(),
        main_image,
        images,
        sections,
        nutrition: helpers::nutrition_from_json(nutrition),
        updated_at: updated_at.to_rfc3339(),
    })
}

/// Adds the catalog's plural data to every ingredient line.
async fn with_plurals(
    sections: Vec<Section>,
    conn: &mut AsyncPgConnection,
) -> Result<Vec<Section<PublicIngredientRef>>, AppError> {
    let ids: Vec<i64> = sections
        .iter()
        .flat_map(|s| &s.ingredients)
        .filter_map(|i| i.ingredient.as_ref().map(|ing| ing.id))
        .collect();
    let plurals: HashMap<i64, (Option<String>, Option<bool>)> = ingredients::table
        .filter(ingredients::id.eq_any(ids))
        .select((
            ingredients::id,
            (ingredients::name_plural, ingredients::weight_plural),
        ))
        .load(conn)
        .await?
        .into_iter()
        .collect();

    let to_public = |ing: IngredientRef| {
        let (plural, weight_plural) = plurals.get(&ing.id).cloned().unwrap_or_default();
        PublicIngredientRef {
            id: ing.id,
            name: ing.name,
            plural,
            weight_plural,
        }
    };
    Ok(sections
        .into_iter()
        .map(|s| Section {
            id: s.id,
            name: s.name,
            ingredients: s
                .ingredients
                .into_iter()
                .map(|i| RecipeIngredient {
                    id: i.id,
                    ingredient: i.ingredient.map(to_public),
                    text: i.text,
                    amount: i.amount,
                    amount_prefix: i.amount_prefix,
                    unit: i.unit,
                    display_name: i.display_name,
                })
                .collect(),
            steps: s.steps,
        })
        .collect())
}

/// Every public response (also errors and 429) must not be indexed or cached:
/// a revoked link has to stop working at once.
async fn public_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Routes under `/api/v1/public` (no auth), rate limited per client IP
/// unless `mode` is `Disabled`.
pub fn public_router(mode: RateLimitMode) -> Router<AppState> {
    let router = Router::new()
        .route("/recipes/{token}", get(get_public_recipe))
        .route("/invites/{token}", get(share_invites::preview_invite));
    let router = if mode == RateLimitMode::Disabled {
        router
    } else {
        let governor_conf = Arc::new(
            GovernorConfigBuilder::default()
                .per_second(1)
                .burst_size(PUBLIC_RATE_LIMIT_BURST)
                .key_extractor(SecureClientIpKeyExtractor { mode })
                .finish()
                .expect("constant positive limits"),
        );
        router.route_layer(GovernorLayer::new(governor_conf).error_handler(governor_error_response))
    };
    // Unmatched public paths answer here, so they carry the headers too.
    router
        .fallback(|| async { AppError::NotFound("Not found".into()) })
        .layer(axum::middleware::map_response(public_headers))
}
