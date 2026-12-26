//! Public read-only links to recipes (Foodly-FE #515) and categories (#872).
//!
//! `GET/POST /recipes/{id}/public-links` and `DELETE
//! /recipes/{id}/public-links/{linkId}`: owner and editors (effective role,
//! also through a group) list, create and revoke them; viewers get 403.
//! Links belong to the recipe, not to their creator.
//! `GET /public/recipes/{token}` (no auth): the current recipe content.
//! `GET /public/categories/{token}` and `.../recipes/{recipeId}`: a category and
//! its recipes; its links are managed in [`crate::api::rest::category_links`].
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
use diesel::sql_types::{Array, BigInt, Bool, Integer, Nullable, Text, Timestamptz};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use rand::rngs::SysRng;
use rand::{RngExt, TryRng, rng};
use tower_governor::GovernorLayer;
use tower_governor::governor::GovernorConfigBuilder;

use super::{PaginatedResponse, helpers, share_invites};
use crate::models::public_link::{
    CopyFromPublicLink, CreatePublicLink, PublicAuthor, PublicCategory, PublicIngredientRef,
    PublicLink, PublicRecipe, PublicRecipePreview,
};
use crate::models::recipe::{ImageRef, IngredientRef, Recipe, RecipeIngredient, Section};
use crate::models::share_invite::InviteKind;
use crate::schema::{
    category_public_links, ingredients, recipe_public_links, recipes, user_categories, users,
};
use crate::{
    AppState, RateLimitMode, SecureClientIpKeyExtractor, error::AppError, governor_error_response,
};

/// Most active (not revoked, not expired) links a recipe or category may have.
pub const MAX_ACTIVE_LINKS: i64 = 20;

/// Public reads per client IP: a burst of this many, then one per second
/// (60 per minute sustained).
pub const PUBLIC_RATE_LIMIT_BURST: u32 = 30;

/// What a link leads to. Links to both follow the same rules and share the code
/// here and in [`super::share_invites`]; who may manage them, the routes check.
#[derive(Debug, Clone, Copy)]
pub enum LinkTarget {
    Recipe(i64),
    Category(i64),
}

impl LinkTarget {
    pub(in crate::api::rest) const fn id(self) -> i64 {
        match self {
            Self::Recipe(id) | Self::Category(id) => id,
        }
    }

    pub(super) const fn noun(self) -> &'static str {
        match self {
            Self::Recipe(_) => "recipe",
            Self::Category(_) => "category",
        }
    }

    /// Table of the public links and its column with the target.
    const fn table(self) -> (&'static str, &'static str) {
        match self {
            Self::Recipe(_) => ("recipe_public_links", "recipe_id"),
            Self::Category(_) => ("category_public_links", "category_id"),
        }
    }
}

impl From<LinkTarget> for InviteKind {
    fn from(target: LinkTarget) -> Self {
        match target {
            LinkTarget::Recipe(_) => Self::Recipe,
            LinkTarget::Category(_) => Self::Category,
        }
    }
}

#[derive(QueryableByName)]
struct LinkRow {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Text)]
    token: String,
    #[diesel(sql_type = Timestamptz)]
    created_at: DateTime<Utc>,
    #[diesel(sql_type = Nullable<BigInt>)]
    created_by: Option<i64>,
    #[diesel(sql_type = Nullable<Timestamptz>)]
    expires_at: Option<DateTime<Utc>>,
}

fn to_link(row: LinkRow) -> PublicLink {
    PublicLink {
        id: row.id,
        token: row.token,
        created_at: row.created_at.to_rfc3339(),
        created_by: row.created_by,
        expires_at: row.expires_at.map(|t| t.to_rfc3339()),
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
pub(in crate::api::rest) fn parse_expires_at(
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

/// SQL: the link is neither revoked nor expired.
pub(in crate::api::rest) const LINK_ACTIVE: &str =
    "revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())";

/// The target's active public links, newest first.
pub(in crate::api::rest) async fn active_links(
    conn: &mut AsyncPgConnection,
    target: LinkTarget,
) -> Result<PaginatedResponse<PublicLink>, AppError> {
    let (table, column) = target.table();
    let rows: Vec<LinkRow> = diesel::sql_query(format!(
        "SELECT id, token, created_at, created_by, expires_at FROM {table}
         WHERE {column} = $1 AND {LINK_ACTIVE} ORDER BY created_at DESC, id DESC"
    ))
    .bind::<BigInt, _>(target.id())
    .load(conn)
    .await?;
    Ok(PaginatedResponse {
        data: rows.into_iter().map(to_link).collect(),
        cursor: None,
        total: None,
    })
}

/// Creates a link. The caller holds the lock on the target, so the cap holds.
pub(in crate::api::rest) async fn insert_link(
    conn: &mut AsyncPgConnection,
    target: LinkTarget,
    u_id: i64,
    expires_at: Option<DateTime<Utc>>,
) -> Result<PublicLink, AppError> {
    if active_links(conn, target).await?.data.len() as i64 >= MAX_ACTIVE_LINKS {
        return Err(AppError::Conflict(format!(
            "a {} has at most {MAX_ACTIVE_LINKS} active public links",
            target.noun()
        )));
    }
    let (table, column) = target.table();
    let row: LinkRow = diesel::sql_query(format!(
        "INSERT INTO {table} ({column}, token, created_by, expires_at) VALUES ($1, $2, $3, $4)
         RETURNING id, token, created_at, created_by, expires_at"
    ))
    .bind::<BigInt, _>(target.id())
    .bind::<Text, _>(generate_token())
    .bind::<BigInt, _>(u_id)
    .bind::<Nullable<Timestamptz>, _>(expires_at)
    .get_result(conn)
    .await?;
    Ok(to_link(row))
}

/// Revokes a link of the target. Revoking it again (or an expired link) is
/// fine; a link of another target or an unknown id is 404.
pub(in crate::api::rest) async fn revoke(
    conn: &mut AsyncPgConnection,
    target: LinkTarget,
    link_id: i64,
) -> Result<StatusCode, AppError> {
    let (table, column) = target.table();
    let found = diesel::sql_query(format!(
        "UPDATE {table} SET revoked_at = COALESCE(revoked_at, now())
         WHERE id = $1 AND {column} = $2"
    ))
    .bind::<BigInt, _>(link_id)
    .bind::<BigInt, _>(target.id())
    .execute(conn)
    .await?;
    if found == 0 {
        return Err(link_not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}

fn link_not_found() -> AppError {
    AppError::NotFound("Public link not found".into())
}

pub(super) async fn list_links(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(r_id): Path<i64>,
) -> Result<Json<PaginatedResponse<PublicLink>>, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_edit(r_id, u_id, &mut conn).await?;
    let links = active_links(&mut conn, LinkTarget::Recipe(r_id)).await?;
    Ok(Json(links))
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
            insert_link(conn, LinkTarget::Recipe(r_id), u_id, expires_at).await
        })
        .await?;
    Ok((StatusCode::CREATED, Json(link)))
}

pub(super) async fn revoke_link(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((r_id, link_id)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_edit(r_id, u_id, &mut conn).await?;
    revoke(&mut conn, LinkTarget::Recipe(r_id), link_id).await
}

/// The recipe id behind `token`: 404 for an unknown token (also after the recipe
/// was deleted, which deletes its links), 410 for a revoked or expired one.
async fn resolve_link(token: &str, conn: &mut AsyncPgConnection) -> Result<i64, AppError> {
    let link = recipe_public_links::table
        .filter(recipe_public_links::token.eq(token))
        .select((
            recipe_public_links::recipe_id,
            recipe_public_links::expires_at,
            recipe_public_links::revoked_at,
        ))
        .first(conn)
        .await
        .optional()?;
    active_target(link)
}

/// Like [`resolve_link`], for a category.
async fn resolve_category_link(token: &str, conn: &mut AsyncPgConnection) -> Result<i64, AppError> {
    let link = category_public_links::table
        .filter(category_public_links::token.eq(token))
        .select((
            category_public_links::category_id,
            category_public_links::expires_at,
            category_public_links::revoked_at,
        ))
        .first(conn)
        .await
        .optional()?;
    active_target(link)
}

type FoundLink = (i64, Option<DateTime<Utc>>, Option<DateTime<Utc>>);

fn active_target(link: Option<FoundLink>) -> Result<i64, AppError> {
    let (id, expires_at, revoked_at) = link.ok_or_else(link_not_found)?;
    check_link_active(expires_at, revoked_at)?;
    Ok(id)
}

async fn get_public_recipe(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<PublicRecipe>, AppError> {
    let mut conn = state.pool.get().await?;
    let r_id = resolve_link(&token, &mut conn).await?;
    Ok(Json(load_public_recipe(r_id, &mut conn).await?))
}

/// What a public link to a category shows, in the order of the category: the
/// recipes whose person who added them may edit them, so nobody publishes what
/// was only shown to them. Looked up on every request.
async fn load_public_recipes(
    conn: &mut AsyncPgConnection,
    c_id: i64,
) -> Result<Vec<PublicRecipePreview>, AppError> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = BigInt)]
        id: i64,
        #[diesel(sql_type = Text)]
        name: String,
        #[diesel(sql_type = Nullable<Text>)]
        time_display: Option<String>,
        #[diesel(sql_type = Nullable<Integer>)]
        work_minutes: Option<i32>,
        #[diesel(sql_type = Nullable<Integer>)]
        overall_minutes: Option<i32>,
        #[diesel(sql_type = Array<Text>)]
        tags: Vec<String>,
        #[diesel(sql_type = Nullable<BigInt>)]
        image_id: Option<i64>,
        #[diesel(sql_type = Nullable<Text>)]
        image_hash: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        image_name: Option<String>,
    }
    let rows: Vec<Row> = diesel::sql_query(format!(
        "SELECT r.id, r.name, r.time_display, r.work_minutes, r.overall_minutes,
                ARRAY(SELECT rt.tag_id FROM recipe_tags rt WHERE rt.recipe_id = r.id
                      ORDER BY rt.position) AS tags,
                i.id AS image_id, i.hash AS image_hash, i.name AS image_name
         FROM category_active_recipes a
         JOIN recipes r ON r.id = a.recipe_id
         LEFT JOIN images i ON i.id = r.main_image_id
         WHERE a.category_id = $1 AND {PUBLISHABLE}
         ORDER BY a.position, a.recipe_id"
    ))
    .bind::<BigInt, _>(c_id)
    .load(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| PublicRecipePreview {
            id: r.id,
            name: r.name,
            tags: r.tags,
            time: r.time_display,
            work_minutes: r.work_minutes,
            overall_minutes: r.overall_minutes,
            main_image: r.image_id.zip(r.image_hash).map(|(id, hash)| ImageRef {
                id,
                hash,
                name: r.image_name,
            }),
        })
        .collect())
}

/// SQL: a row `a` of `category_active_recipes` shows up in a public link: the
/// person who added it has the base role owner or editor.
const PUBLISHABLE: &str = "a.rank = 2";

async fn get_public_category(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<PublicCategory>, AppError> {
    let mut conn = state.pool.get().await?;
    let c_id = resolve_category_link(&token, &mut conn).await?;
    let (name, color, color_light, color_dark, owner): (
        String,
        String,
        Option<String>,
        Option<String>,
        String,
    ) = user_categories::table
        .inner_join(users::table.on(users::id.eq(user_categories::user_id)))
        .filter(user_categories::id.eq(c_id))
        .select((
            user_categories::name,
            user_categories::color,
            user_categories::color_light,
            user_categories::color_dark,
            users::name,
        ))
        .first(&mut conn)
        .await?;
    Ok(Json(PublicCategory {
        name,
        color,
        color_light,
        color_dark,
        owner: PublicAuthor {
            display_name: owner,
        },
        recipes: load_public_recipes(&mut conn, c_id).await?,
    }))
}

/// 404 for a recipe the link does not show, whether it exists or not.
async fn resolve_category_recipe(
    token: &str,
    r_id: i64,
    conn: &mut AsyncPgConnection,
) -> Result<i64, AppError> {
    #[derive(QueryableByName)]
    struct Shown {
        #[diesel(sql_type = Bool)]
        shown: bool,
    }
    let c_id = resolve_category_link(token, conn).await?;
    let found: Shown = diesel::sql_query(format!(
        "SELECT EXISTS (SELECT 1 FROM category_active_recipes a
                        WHERE a.category_id = $1 AND a.recipe_id = $2 AND {PUBLISHABLE}) AS shown"
    ))
    .bind::<BigInt, _>(c_id)
    .bind::<BigInt, _>(r_id)
    .get_result(conn)
    .await?;
    if !found.shown {
        return Err(AppError::NotFound("Recipe not found".into()));
    }
    Ok(r_id)
}

async fn get_public_category_recipe(
    State(state): State<AppState>,
    Path((token, r_id)): Path<(String, i64)>,
) -> Result<Json<PublicRecipe>, AppError> {
    let mut conn = state.pool.get().await?;
    let r_id = resolve_category_recipe(&token, r_id, &mut conn).await?;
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
    let r_id = match (
        payload.recipe_token,
        payload.category_token,
        payload.recipe_id,
    ) {
        (Some(token), None, None) => resolve_link(&token, &mut conn).await?,
        (None, Some(token), Some(r_id)) => resolve_category_recipe(&token, r_id, &mut conn).await?,
        _ => {
            return Err(AppError::Unprocessable(
                "expected either recipeToken, or categoryToken and recipeId".into(),
            ));
        }
    };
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
        .route("/categories/{token}", get(get_public_category))
        .route(
            "/categories/{token}/recipes/{recipe_id}",
            get(get_public_category_recipe),
        )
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
