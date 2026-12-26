//! REST API endpoints for recipe management.
//!
//! Provides handlers for listing, creating, reading, updating, deleting,
//! and copying recipes using PostgreSQL via `diesel-async`.
mod comments;
mod helpers;
mod notes;
pub(super) mod public_links;
pub(super) mod share_invites;
mod sharing;

pub use public_links::{PUBLIC_RATE_LIMIT_BURST, public_router};
pub use share_invites::invites_router;

use crate::api::rest::category_sharing;
use crate::models::recipe::{
    CreateRecipe, ImageRef, Order, Recipe, RecipeAccessRights, RecipeFilters, RecipePreview,
    RecipeRole, RecipeSearchQuery, RecipeShareState, RecipeSyncState, SetRating, UserRating,
    rating_to_quarters,
};
use crate::{AppState, error::AppError};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get, post, put},
};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::Bool;
use diesel_async::{AsyncConnection, RunQueryDsl};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use crate::schema::{
    category_access, category_active_recipes, images, recipe_access, recipe_category_shares,
    recipe_editors, recipe_groups, recipe_tags, recipe_viewers, recipes, user_ratings,
};

/// Dynamically composed WHERE condition over `recipes` for the search query.
type Cond<'a> = Box<dyn BoxableExpression<recipes::table, diesel::pg::Pg, SqlType = Bool> + 'a>;

use chrono::{DateTime, Utc};

/// Row shape for the recipe metadata queries (notes as DB-native `text[]`).
type RecipeRow = (
    i64,
    i64,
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
    DateTime<Utc>,
    i64,
);

/// Configures and returns the Axum router for recipe endpoints.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_recipes).post(create_recipe))
        .route("/search", post(search_recipes))
        .route("/sync-state", get(sync_state))
        .route("/from-public-link", post(public_links::copy_from_link))
        .route(
            "/{id}",
            get(get_recipe).put(update_recipe).delete(delete_recipe),
        )
        .route("/{id}/copy", post(copy_recipe))
        .route(
            "/{id}/ratings/me",
            axum::routing::put(set_my_rating).delete(delete_my_rating),
        )
        .route(
            "/{id}/notes/me",
            get(notes::get_my_note).put(notes::put_my_note),
        )
        .route(
            "/{id}/comments",
            get(comments::list_comments).post(comments::add_comment),
        )
        .route(
            "/{id}/comments/{comment_id}",
            delete(comments::delete_comment),
        )
        .route("/{id}/editors", put(sharing::set_editors))
        .route("/{id}/viewers", put(sharing::set_viewers))
        .route("/{id}/groups", put(sharing::set_groups))
        .route("/{id}/members/me", delete(sharing::leave_recipe))
        .route("/{id}/access", get(sharing::category_access))
        .route("/{id}/owner", put(sharing::transfer_ownership))
        .route(
            "/{id}/public-links",
            get(public_links::list_links).post(public_links::create_link),
        )
        .route(
            "/{id}/public-links/{link_id}",
            delete(public_links::revoke_link),
        )
        .route(
            "/{id}/invites",
            get(share_invites::list_invites).post(share_invites::create_invite),
        )
        .route(
            "/{id}/invites/{invite_id}",
            delete(share_invites::revoke_invite),
        )
}

/// Hard ceiling for the `page` query parameter. `offset = (page - 1) * limit`
/// walks and discards every skipped row, so an unbounded page is a cheap `DoS`
/// lever — and `page = i64::MAX` would overflow the offset computation.
pub const MAX_PAGE: i64 = 10_000;

#[derive(Deserialize)]
pub struct PaginationQuery {
    pub page: Option<i64>,
    pub limit: Option<i64>,
}

#[derive(Serialize)]
pub struct PaginatedResponse<T> {
    pub data: Vec<T>,
    pub cursor: Option<String>,
    /// Number of matches across all pages; only the recipe list/search sets it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
}

/// Column tuple shared by the recipe metadata queries (matches `RecipeRow`).
macro_rules! recipe_cols {
    () => {
        (
            recipes::id,
            recipes::owner_id,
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
            recipes::created_at,
            recipes::updated_at,
            recipes::sync_version,
        )
    };
}

async fn get_recipe(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
) -> Result<Json<Recipe>, AppError> {
    let u_id = user_id;

    let mut conn = state.pool.get().await?;

    let (rec, nutrition) = recipes::table
        .filter(recipes::id.eq(r_id))
        .select((recipe_cols!(), recipes::nutrition))
        .first::<(RecipeRow, Option<serde_json::Value>)>(&mut conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("Recipe not found".into()))?;

    let (
        id,
        owner_id,
        name,
        source,
        time_display,
        work_minutes,
        overall_minutes,
        size_number,
        size_text,
        size_note,
        notes,
        main_image_id,
        created_at,
        updated_at,
        sync_version,
    ) = rec;

    let editors: Vec<i64> = recipe_editors::table
        .filter(recipe_editors::recipe_id.eq(r_id))
        .select(recipe_editors::user_id)
        .load(&mut conn)
        .await?;

    let viewers: Vec<i64> = recipe_viewers::table
        .filter(recipe_viewers::recipe_id.eq(r_id))
        .select(recipe_viewers::user_id)
        .load(&mut conn)
        .await?;

    let (my_role, my_access_since): (String, DateTime<Utc>) = recipe_access::table
        .filter(recipe_access::recipe_id.eq(r_id))
        .filter(recipe_access::user_id.eq(u_id))
        .select((recipe_access::role, recipe_access::since))
        .first(&mut conn)
        .await
        .optional()?
        .ok_or(AppError::Forbidden)?;

    let groups: Vec<(i64, String)> = recipe_groups::table
        .filter(recipe_groups::recipe_id.eq(r_id))
        .order(recipe_groups::group_id.asc())
        .select((recipe_groups::group_id, recipe_groups::role))
        .load(&mut conn)
        .await?;
    let (editor_groups, viewer_groups) = split_group_roles(groups);
    let category_share = helpers::category_shares(&[r_id], &mut conn)
        .await?
        .remove(&r_id);

    let tags = helpers::fetch_tags(r_id, &mut conn).await?;
    let (main_image, gallery_images) =
        helpers::fetch_images(r_id, main_image_id, &mut conn).await?;

    let sections = helpers::fetch_sections(r_id, &mut conn).await?;

    let rating: Vec<UserRating> = user_ratings::table
        .filter(user_ratings::recipe_id.eq(r_id))
        .order(user_ratings::user_id.asc())
        .select((user_ratings::user_id, user_ratings::rating_quarters))
        .load::<(i64, i16)>(&mut conn)
        .await?
        .into_iter()
        .map(|(user, quarters)| UserRating::from_quarters(user, quarters))
        .collect();

    let recipe = Recipe {
        id,
        owner: owner_id,
        editors,
        viewers,
        editor_groups,
        viewer_groups,
        name,
        tags,
        source,
        rating,
        time: time_display,
        work_minutes,
        overall_minutes,
        size_number,
        size_text,
        size_note,
        notes: notes.into_iter().flatten().collect(),
        main_image,
        images: gallery_images,
        sections,
        nutrition: helpers::nutrition_from_json(nutrition),
        created_at: Some(created_at.to_rfc3339()),
        updated_at: Some(updated_at.to_rfc3339()),
        sync_version,
        my_access_since: Some(my_access_since.to_rfc3339()),
        my_role: RecipeRole::from_db(&my_role),
        category_share,
    };
    Ok(Json(recipe))
}

#[derive(Serialize)]
struct SyncStateResponse {
    data: Vec<RecipeSyncState>,
}

/// `GET /recipes/sync-state`: every recipe the caller can read (owner, direct,
/// group and category shares, via `recipe_access`), ordered by id and not paginated, so
/// a client can diff its whole cache in one request.
async fn sync_state(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
) -> Result<Json<SyncStateResponse>, AppError> {
    let mut conn = state.pool.get().await?;
    let rows: Vec<(i64, i64, String, DateTime<Utc>)> = recipe_access::table
        .inner_join(recipes::table.on(recipes::id.eq(recipe_access::recipe_id)))
        .filter(recipe_access::user_id.eq(u_id))
        .order(recipes::id.asc())
        .select((
            recipes::id,
            recipes::sync_version,
            recipe_access::role,
            recipe_access::since,
        ))
        .load(&mut conn)
        .await?;
    let data = rows
        .into_iter()
        .map(|(id, sync_version, role, since)| RecipeSyncState {
            id,
            sync_version,
            my_role: RecipeRole::from_db(&role),
            my_access_since: since.to_rfc3339(),
        })
        .collect();
    Ok(Json(SyncStateResponse { data }))
}

/// Splits `(group_id, role)` rows into editor and viewer group ids.
fn split_group_roles(rows: Vec<(i64, String)>) -> (Vec<i64>, Vec<i64>) {
    let (editors, viewers): (Vec<_>, Vec<_>) =
        rows.into_iter().partition(|(_, role)| role == "editor");
    (
        editors.into_iter().map(|(id, _)| id).collect(),
        viewers.into_iter().map(|(id, _)| id).collect(),
    )
}

async fn create_recipe(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(mut payload): Json<CreateRecipe>,
) -> Result<Json<Recipe>, AppError> {
    helpers::validate_recipe_limits(&payload)?;
    let mut conn = state.pool.get().await?;
    helpers::link_ingredient_lines(&mut payload.sections, &mut conn).await?;
    drop(conn);
    insert_recipe(state, user_id, payload, None).await
}

/// Creates a recipe owned by `user_id`. `copied_from` is the source recipe of
/// a copy: its images may be reused even if they belong to someone else.
async fn insert_recipe(
    state: AppState,
    user_id: i64,
    mut payload: CreateRecipe,
    copied_from: Option<i64>,
) -> Result<Json<Recipe>, AppError> {
    if payload.name.is_empty() {
        return Err(AppError::Unprocessable("Name cannot be empty".into()));
    }
    helpers::validate_recipe_limits(&payload)?;

    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    let rec_id = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let attached_to: Vec<i64> = copied_from.into_iter().collect();
            helpers::check_image_refs(u_id, &payload, &attached_to, conn).await?;
            let tag_ids = helpers::resolve_tags(&payload.tags, conn).await?;
            helpers::rewrite_payload_tag_tokens(&mut payload, conn).await?;
            let rec_id: i64 = diesel::insert_into(recipes::table)
                .values((
                    recipes::owner_id.eq(u_id),
                    recipes::name.eq(payload.name.clone()),
                    recipes::source.eq(payload.source.clone()),
                    recipes::time_display.eq(payload.time.clone()),
                    recipes::work_minutes.eq(payload.work_minutes),
                    recipes::overall_minutes.eq(payload.overall_minutes),
                    recipes::size_number.eq(helpers::size_number_value(payload.size_number)),
                    recipes::size_text.eq(payload.size_text.clone()),
                    recipes::size_note.eq(payload.size_note.clone()),
                    recipes::notes.eq(payload.notes.clone()),
                    recipes::main_image_id.eq(payload.main_image),
                    recipes::nutrition.eq(helpers::nutrition_json(
                        payload.nutrition.as_ref().and_then(Option::as_ref),
                    )?),
                ))
                .returning(recipes::id)
                .get_result(conn)
                .await?;

            helpers::insert_recipe_tags(rec_id, tag_ids, conn).await?;
            helpers::insert_recipe_images(rec_id, payload.images.clone(), conn).await?;

            for (s_pos, sec) in payload.sections.into_iter().enumerate() {
                helpers::insert_section(sec, rec_id, s_pos, conn).await?;
            }

            Ok(rec_id)
        })
        .await?;

    get_recipe(State(state), Extension(user_id), Path(rec_id)).await
}

async fn update_recipe(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Json(mut payload): Json<CreateRecipe>,
) -> Result<Json<Recipe>, AppError> {
    if payload.name.is_empty() {
        return Err(AppError::Unprocessable("Name cannot be empty".into()));
    }
    helpers::validate_recipe_limits(&payload)?;
    let base_updated_at = helpers::parse_base_updated_at(payload.base_updated_at.as_ref())?;

    let u_id = user_id;

    let mut conn = state.pool.get().await?;

    conn.transaction::<_, AppError, _>(async move |conn| {
        helpers::check_can_edit(r_id, u_id, conn).await?;
        if let Some(base) = base_updated_at {
            helpers::check_not_stale(r_id, base, conn).await?;
        }
        helpers::check_image_refs(u_id, &payload, &[r_id], conn).await?;
        helpers::link_ingredient_lines(&mut payload.sections, conn).await?;
        let tag_ids = helpers::resolve_tags(&payload.tags, conn).await?;
        helpers::rewrite_payload_tag_tokens(&mut payload, conn).await?;
        helpers::update_recipe_metadata(r_id, &payload, conn).await?;
        helpers::replace_recipe_tags(r_id, tag_ids, conn).await?;
        helpers::replace_recipe_images(r_id, payload.images.clone(), conn).await?;
        let sections = std::mem::take(&mut payload.sections);
        helpers::replace_recipe_sections(r_id, sections, conn).await?;
        Ok(())
    })
    .await?;

    get_recipe(State(state), Extension(user_id), Path(r_id)).await
}

async fn delete_recipe(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
) -> Result<axum::http::StatusCode, AppError> {
    let u_id = user_id;

    let mut conn = state.pool.get().await?;

    let res = conn
        .transaction::<_, AppError, _>(async move |conn| {
            category_sharing::lock_categories_with_recipe(conn, r_id, u_id).await?;
            Ok(diesel::delete(recipes::table)
                .filter(recipes::id.eq(r_id))
                .filter(recipes::owner_id.eq(u_id))
                .execute(conn)
                .await?)
        })
        .await?;

    if res == 0 {
        // Either not found or forbidden
        let exists = recipes::table
            .filter(recipes::id.eq(r_id))
            .select(recipes::id)
            .first::<i64>(&mut conn)
            .await
            .optional()?
            .is_some();
        if exists {
            return Err(AppError::Forbidden);
        }
        return Err(AppError::NotFound("Recipe not found".into()));
    }

    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// `POST /recipes/{id}/copy`: creates a copy of `{id}` owned by the caller.
///
/// With an empty body the source is copied 1:1 with " (Copy)" appended to its
/// name. With a `CreateRecipe` body, the recipe from the body is created as
/// is, e.g. the source edited in the client before saving; it may reuse the
/// source's images. Either way the caller needs read access to `{id}`.
async fn copy_recipe(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(id): Path<i64>,
    body: Bytes,
) -> Result<Json<Recipe>, AppError> {
    // An empty body counts as "no body" whatever the `Content-Type`, so
    // clients that send a JSON header on every POST keep the 1:1 copy.
    let create_payload = if body.is_empty() {
        let original = get_recipe(State(state.clone()), Extension(user_id), Path(id))
            .await?
            .0;
        helpers::create_recipe_copy(original)
    } else {
        let mut conn = state.pool.get().await?;
        helpers::check_can_read(id, user_id, &mut conn).await?;
        let mut payload = Json::<CreateRecipe>::from_bytes(&body)
            .map_err(|rejection| match rejection.status() {
                StatusCode::UNPROCESSABLE_ENTITY => AppError::Unprocessable(rejection.body_text()),
                status => AppError::Coded(status, "BAD_REQUEST", rejection.body_text()),
            })?
            .0;
        helpers::validate_recipe_limits(&payload)?;
        helpers::link_ingredient_lines(&mut payload.sections, &mut conn).await?;
        payload
    };

    insert_recipe(state, user_id, create_payload, Some(id)).await
}

/// `PUT /recipes/{id}/ratings/me`: sets or replaces the caller's rating.
/// Any access level may rate; ratings live outside `recipes`, so the
/// recipe's `updated_at` stays untouched.
async fn set_my_rating(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Json(payload): Json<SetRating>,
) -> Result<Json<UserRating>, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_read(r_id, user_id, &mut conn).await?;

    let quarters = rating_to_quarters(payload.rating).ok_or_else(|| {
        AppError::Unprocessable("rating must be between 1 and 5 in steps of 0.25".into())
    })?;

    diesel::insert_into(user_ratings::table)
        .values((
            user_ratings::recipe_id.eq(r_id),
            user_ratings::user_id.eq(user_id),
            user_ratings::rating_quarters.eq(quarters),
        ))
        .on_conflict((user_ratings::recipe_id, user_ratings::user_id))
        .do_update()
        .set(user_ratings::rating_quarters.eq(quarters))
        .execute(&mut conn)
        .await?;

    Ok(Json(UserRating::from_quarters(user_id, quarters)))
}

/// `DELETE /recipes/{id}/ratings/me`: 204 whether or not a rating existed.
async fn delete_my_rating(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
) -> Result<axum::http::StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_read(r_id, user_id, &mut conn).await?;

    diesel::delete(
        user_ratings::table
            .filter(user_ratings::recipe_id.eq(r_id))
            .filter(user_ratings::user_id.eq(user_id)),
    )
    .execute(&mut conn)
    .await?;

    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// The user's effective role and `myAccessSince` on every recipe they can see.
/// A search needs it for `total`, the page, the role filter, the sort and the
/// response; loading it once spares it evaluating `recipe_access` each time.
type MyAccess = HashMap<i64, (Option<RecipeRole>, DateTime<Utc>)>;

async fn load_my_access(
    u_id: i64,
    conn: &mut diesel_async::AsyncPgConnection,
) -> Result<MyAccess, AppError> {
    Ok(recipe_access::table
        .filter(recipe_access::user_id.eq(u_id))
        .select((
            recipe_access::recipe_id,
            recipe_access::role,
            recipe_access::since,
        ))
        .load::<(i64, String, DateTime<Utc>)>(conn)
        .await?
        .into_iter()
        .map(|(id, role, since)| (id, (RecipeRole::from_db(&role), since)))
        .collect())
}

/// Recipes whose effective role for the user is `role`.
fn role_guard(access: &MyAccess, role: RecipeRole) -> Cond<'static> {
    let ids: Vec<i64> = access
        .iter()
        .filter(|(_, (r, _))| *r == Some(role))
        .map(|(id, _)| *id)
        .collect();
    Box::new(recipes::id.eq_any(ids))
}

/// Recipes with a direct, group or category share in `role` (`editor` or
/// `viewer`).
fn shared_as_guard(role: &'static str) -> Cond<'static> {
    let direct: Cond = if role == "editor" {
        Box::new(diesel::dsl::exists(
            recipe_editors::table.filter(recipe_editors::recipe_id.eq(recipes::id)),
        ))
    } else {
        Box::new(diesel::dsl::exists(
            recipe_viewers::table.filter(recipe_viewers::recipe_id.eq(recipes::id)),
        ))
    };
    Box::new(
        direct
            .or(diesel::dsl::exists(
                recipe_groups::table
                    .filter(recipe_groups::recipe_id.eq(recipes::id))
                    .filter(recipe_groups::role.eq(role)),
            ))
            .or(diesel::dsl::exists(
                recipe_category_shares::table
                    .filter(recipe_category_shares::recipe_id.eq(recipes::id))
                    .filter(recipe_category_shares::role.eq(role)),
            )),
    )
}

/// Recipes shared with group `g_id`, directly or through a category, in either
/// role.
fn group_share_guard(g_id: i64) -> Cond<'static> {
    let direct = diesel::dsl::exists(
        recipe_groups::table
            .filter(recipe_groups::recipe_id.eq(recipes::id))
            .filter(recipe_groups::group_id.eq(g_id)),
    );
    Box::new(
        direct.or(diesel::dsl::exists(
            recipe_category_shares::table
                .filter(recipe_category_shares::recipe_id.eq(recipes::id))
                .filter(recipe_category_shares::group_id.eq(g_id)),
        )),
    )
}

/// Recipes in category `c_id` as the user sees it. A category that is neither
/// theirs nor shared with them matches nothing: an id must not reveal which
/// recipes someone else put there. What the owner added but cannot pass on
/// (`rank` is `NULL`) is only there for the owner.
fn category_guard(u_id: i64, c_id: i64) -> Cond<'static> {
    let in_category = diesel::dsl::exists(
        category_active_recipes::table
            .filter(category_active_recipes::recipe_id.eq(recipes::id))
            .filter(category_active_recipes::category_id.eq(c_id))
            .filter(
                category_active_recipes::rank
                    .is_not_null()
                    .or(category_active_recipes::added_by.eq(u_id)),
            ),
    );
    let visible = diesel::dsl::exists(
        category_access::table
            .filter(category_access::category_id.eq(c_id))
            .filter(category_access::user_id.eq(u_id)),
    );
    Box::new(in_category.and(visible))
}

fn nonempty<T>(opt: &Option<Vec<T>>) -> Option<&Vec<T>> {
    opt.as_ref().filter(|v| !v.is_empty())
}

/// Upper bound for the AND-filter arrays (`categories`, `tags`, `ingredients`).
/// Every value becomes its own `EXISTS` sub-select plus bind parameter, so an
/// unbounded array can exceed Postgres' 65535-bind limit and blow up query
/// planning.
const MAX_FILTER_VALUES: usize = 100;

/// Upper bound for the enum filter arrays (`accessRights`, `shareStates`).
/// Each enum only has three variants, so anything beyond a few entries is
/// redundant — and every entry would otherwise add a level to the OR-tree,
/// which diesel walks (and drops) recursively.
const MAX_ENUM_FILTER_VALUES: usize = 10;

fn validate_filter_limits(filters: &RecipeFilters) -> Result<(), AppError> {
    let check = |field: &str, len: Option<usize>, max: usize| -> Result<(), AppError> {
        if matches!(len, Some(n) if n > max) {
            return Err(AppError::Unprocessable(format!(
                "{field} accepts at most {max} entries"
            )));
        }
        Ok(())
    };
    check(
        "categories",
        filters.categories.as_ref().map(Vec::len),
        MAX_FILTER_VALUES,
    )?;
    check(
        "tags",
        filters.tags.as_ref().map(Vec::len),
        MAX_FILTER_VALUES,
    )?;
    check(
        "ingredients",
        filters.ingredients.as_ref().map(Vec::len),
        MAX_FILTER_VALUES,
    )?;
    check(
        "accessRights",
        filters.access_rights.as_ref().map(Vec::len),
        MAX_ENUM_FILTER_VALUES,
    )?;
    check(
        "shareStates",
        filters.share_states.as_ref().map(Vec::len),
        MAX_ENUM_FILTER_VALUES,
    )?;
    Ok(())
}

/// Sort fields `fetch_recipes` knows how to translate into SQL. The `snake_case`
/// spellings are long-standing aliases and stay accepted; misspellings such as
/// "worktime" are not.
const SORT_FIELDS: &[&str] = &[
    "name",
    "workTime",
    "work_time",
    "totalTime",
    "total_time",
    "rating",
    "accessSince",
    "createdAt",
    "created_at",
    "updatedAt",
    "updated_at",
];

/// Rejects unknown `sort.field` values instead of silently ordering by id,
/// which made clients believe they were sorting by the requested field.
fn validate_sort_field(field: &str) -> Result<(), AppError> {
    if SORT_FIELDS.contains(&field) {
        Ok(())
    } else {
        Err(unsupported_sort_field(field))
    }
}

fn unsupported_sort_field(field: &str) -> AppError {
    AppError::Unprocessable(format!(
        "sort.field must be one of {} (got {field:?})",
        SORT_FIELDS.join(", ")
    ))
}

/// The WHERE condition of a search: visibility plus the requested filters.
/// Built once for the page query and once for `total`, so both always match.
fn search_condition(
    u_id: i64,
    access: &MyAccess,
    filters: Option<&RecipeFilters>,
) -> Cond<'static> {
    // Visibility guard is always applied.
    let visible: Vec<i64> = access.keys().copied().collect();
    let mut guard: Cond = Box::new(recipes::id.eq_any(visible));

    if let Some(f) = filters {
        // The group's visibility (404) is checked by the caller, which has the connection.
        if let Some(g_id) = f.group {
            guard = and(guard, group_share_guard(g_id));
        }

        let has_access = nonempty(&f.access_rights).is_some();
        let has_shares = nonempty(&f.share_states).is_some();

        if has_access || has_shares {
            // OR-combination of the requested access/share conditions,
            // seeded with `false` so an empty request matches nothing.
            let mut or_cond: Cond = Box::new(diesel::dsl::sql::<Bool>("1=0"));

            if let Some(accs) = nonempty(&f.access_rights) {
                // Dedupe: every entry nests the OR-tree one level deeper, and
                // diesel walks that tree recursively.
                let mut seen = HashSet::new();
                for a in accs.iter().filter(|a| seen.insert(*a)) {
                    let branch: Cond = match a {
                        RecipeAccessRights::Owner => Box::new(recipes::owner_id.eq(u_id)),
                        RecipeAccessRights::Editor => role_guard(access, RecipeRole::Editor),
                        RecipeAccessRights::Viewer => role_guard(access, RecipeRole::Viewer),
                    };
                    or_cond = Box::new(or_cond.or(branch));
                }
            }

            if let Some(shs) = nonempty(&f.share_states) {
                let mut seen = HashSet::new();
                for s in shs.iter().filter(|s| seen.insert(*s)) {
                    let branch: Cond = match s {
                        RecipeShareState::Private => Box::new(
                            recipes::owner_id
                                .eq(u_id)
                                .and(diesel::dsl::not(shared_as_guard("editor")))
                                .and(diesel::dsl::not(shared_as_guard("viewer"))),
                        ),
                        RecipeShareState::Shared => shared_as_guard("viewer"),
                        RecipeShareState::Collaborative => shared_as_guard("editor"),
                    };
                    or_cond = Box::new(or_cond.or(branch));
                }
            }

            guard = and(guard, or_cond);
        }

        // AND-filters: every requested value must be present on the recipe.
        if let Some(cats) = nonempty(&f.categories) {
            for c in cats {
                guard = and(guard, category_guard(u_id, *c));
            }
        }

        if let Some(tags) = nonempty(&f.tags) {
            let mut cond: Cond = Box::new(diesel::dsl::exists(
                recipe_tags::table
                    .filter(recipe_tags::recipe_id.eq(recipes::id))
                    .filter(recipe_tags::tag_id.eq(tags[0].clone())),
            ));
            for t in &tags[1..] {
                cond = Box::new(
                    cond.and(Box::new(diesel::dsl::exists(
                        recipe_tags::table
                            .filter(recipe_tags::recipe_id.eq(recipes::id))
                            .filter(recipe_tags::tag_id.eq(t.clone())),
                    )) as Cond),
                );
            }
            guard = and(guard, cond);
        }

        if let Some(ings) = nonempty(&f.ingredients) {
            let mut cond: Cond = Box::new(diesel::dsl::exists(
                crate::schema::sections::table
                    .inner_join(crate::schema::recipe_ingredients::table)
                    .filter(crate::schema::sections::recipe_id.eq(recipes::id))
                    .filter(crate::schema::recipe_ingredients::ingredient_id.eq(ings[0])),
            ));
            for i in &ings[1..] {
                cond = Box::new(
                    cond.and(Box::new(diesel::dsl::exists(
                        crate::schema::sections::table
                            .inner_join(crate::schema::recipe_ingredients::table)
                            .filter(crate::schema::sections::recipe_id.eq(recipes::id))
                            .filter(crate::schema::recipe_ingredients::ingredient_id.eq(*i)),
                    )) as Cond),
                );
            }
            guard = and(guard, cond);
        }

        if let Some(max_time) = f.max_work_time {
            guard = and(
                guard,
                Box::new(recipes::work_minutes.assume_not_null().le(max_time)) as Cond,
            );
        }
    }

    guard
}

fn and(a: Cond<'static>, b: Cond<'static>) -> Cond<'static> {
    Box::new(a.and(b))
}

async fn fetch_recipes(
    state: &AppState,
    user_id: i64,
    pagination: PaginationQuery,
    query: RecipeSearchQuery,
) -> Result<PaginatedResponse<RecipePreview>, AppError> {
    let u_id = user_id;
    let limit = pagination.limit.unwrap_or(20).clamp(1, 100);
    let page = pagination.page.unwrap_or(1).clamp(1, MAX_PAGE);
    let offset = (page - 1) * limit;

    // Reject oversized filter arrays before building the (EXISTS-per-value) SQL.
    if let Some(f) = &query.filters {
        validate_filter_limits(f)?;
    }

    if let Some(s) = &query.sort {
        validate_sort_field(&s.field)?;
    }

    let mut conn = state.pool.get().await?;

    if let Some(g_id) = query.filters.as_ref().and_then(|f| f.group) {
        crate::api::rest::groups::visible_group(&mut conn, g_id, u_id).await?;
    }

    let access = load_my_access(u_id, &mut conn).await?;

    let total: i64 = recipes::table
        .into_boxed()
        .filter(search_condition(u_id, &access, query.filters.as_ref()))
        .count()
        .get_result(&mut conn)
        .await?;

    let mut q = recipes::table
        .select(recipe_cols!())
        .into_boxed()
        .filter(search_condition(u_id, &access, query.filters.as_ref()));

    // Sorting
    if let Some(s) = &query.sort {
        let desc = s.order == Order::Desc;
        match s.field.as_str() {
            "name" => {
                if desc {
                    q = q.then_order_by(recipes::name.desc().nulls_last());
                } else {
                    q = q.then_order_by(recipes::name.asc().nulls_last());
                }
            }
            "workTime" | "work_time" => {
                if desc {
                    q = q.then_order_by(recipes::work_minutes.desc().nulls_last());
                } else {
                    q = q.then_order_by(recipes::work_minutes.asc().nulls_last());
                }
            }
            "totalTime" | "total_time" => {
                if desc {
                    q = q.then_order_by(recipes::overall_minutes.desc().nulls_last());
                } else {
                    q = q.then_order_by(recipes::overall_minutes.asc().nulls_last());
                }
            }
            "rating" => {
                // No COALESCE: unrated recipes have a NULL average and NULLS
                // LAST keeps them at the end in both directions. (`AVG` is numeric;
                // the declared SQL type is irrelevant inside ORDER BY.)
                let dir = if desc { "DESC" } else { "ASC" };
                q = q.then_order_by(diesel::dsl::sql::<diesel::sql_types::Double>(&format!(
                    "(SELECT AVG(rating_quarters) / 4.0 FROM user_ratings WHERE recipe_id = recipes.id) {dir} NULLS LAST"
                )));
            }
            "createdAt" | "created_at" => {
                if desc {
                    q = q.then_order_by(recipes::created_at.desc());
                } else {
                    q = q.then_order_by(recipes::created_at.asc());
                }
            }
            "updatedAt" | "updated_at" => {
                if desc {
                    q = q.then_order_by(recipes::updated_at.desc());
                } else {
                    q = q.then_order_by(recipes::updated_at.asc());
                }
            }
            "accessSince" => {
                // The visible ids in the order of `myAccessSince`, ties by id.
                let mut ids: Vec<(DateTime<Utc>, i64)> = access
                    .iter()
                    .map(|(id, (_, since))| (*since, *id))
                    .collect();
                ids.sort_unstable_by(|a, b| {
                    let since = a.0.cmp(&b.0);
                    (if desc { since.reverse() } else { since }).then(a.1.cmp(&b.1))
                });
                let ids: Vec<i64> = ids.into_iter().map(|(_, id)| id).collect();
                q = q.then_order_by(
                    diesel::dsl::sql::<diesel::sql_types::Nullable<diesel::sql_types::Integer>>(
                        "array_position(",
                    )
                    .bind::<diesel::sql_types::Array<diesel::sql_types::BigInt>, _>(ids)
                    .sql(", recipes.id)"),
                );
            }
            other => {
                // Guard rail: a field accepted by `validate_sort_field` but
                // missing this match must fail loudly, never fall back to id.
                return Err(unsupported_sort_field(other));
            }
        }
    }

    // Always tie-break on id: without a total order, offset paging repeats or
    // skips rows whose primary sort value is equal.
    q = q.then_order_by(recipes::id.asc());

    let mut records = q
        .limit(limit + 1)
        .offset(offset)
        .load::<RecipeRow>(&mut conn)
        .await?;

    let has_more = records.len() > limit as usize;
    if has_more {
        records.pop();
    }

    let ids: Vec<i64> = records.iter().map(|r| r.0).collect();

    // Batch-load the per-recipe aggregates for the page.
    let editors: Vec<(i64, i64)> = if ids.is_empty() {
        vec![]
    } else {
        recipe_editors::table
            .filter(recipe_editors::recipe_id.eq_any(&ids))
            .select((recipe_editors::recipe_id, recipe_editors::user_id))
            .load(&mut conn)
            .await?
    };

    let viewers: Vec<(i64, i64)> = if ids.is_empty() {
        vec![]
    } else {
        recipe_viewers::table
            .filter(recipe_viewers::recipe_id.eq_any(&ids))
            .select((recipe_viewers::recipe_id, recipe_viewers::user_id))
            .load(&mut conn)
            .await?
    };

    let group_shares: Vec<(i64, i64, String)> = if ids.is_empty() {
        vec![]
    } else {
        recipe_groups::table
            .filter(recipe_groups::recipe_id.eq_any(&ids))
            .order(recipe_groups::group_id.asc())
            .select((
                recipe_groups::recipe_id,
                recipe_groups::group_id,
                recipe_groups::role,
            ))
            .load(&mut conn)
            .await?
    };

    let category_shares = helpers::category_shares(&ids, &mut conn).await?;

    let tags: Vec<(i64, String)> = if ids.is_empty() {
        vec![]
    } else {
        recipe_tags::table
            .filter(recipe_tags::recipe_id.eq_any(&ids))
            .order(recipe_tags::position.asc())
            .select((recipe_tags::recipe_id, recipe_tags::tag_id))
            .load(&mut conn)
            .await?
    };

    let ratings: Vec<(i64, i64, i16)> = if ids.is_empty() {
        vec![]
    } else {
        user_ratings::table
            .filter(user_ratings::recipe_id.eq_any(&ids))
            .order(user_ratings::user_id.asc())
            .select((
                user_ratings::recipe_id,
                user_ratings::user_id,
                user_ratings::rating_quarters,
            ))
            .load(&mut conn)
            .await?
    };

    // Batch-load the main images for the page (join via recipes.main_image_id).
    let main_image_ids: Vec<i64> = records.iter().filter_map(|r| r.11).collect();
    let main_images: Vec<(i64, String, Option<String>)> = if main_image_ids.is_empty() {
        vec![]
    } else {
        images::table
            .filter(images::id.eq_any(&main_image_ids))
            .select((images::id, images::hash, images::name))
            .load(&mut conn)
            .await?
    };
    let image_map: HashMap<i64, ImageRef> = main_images
        .into_iter()
        .map(|(id, hash, name)| (id, ImageRef { id, hash, name }))
        .collect();

    let mut data = Vec::with_capacity(records.len());
    for rec in records {
        let (
            id,
            owner_id,
            name,
            source,
            time_display,
            work_minutes,
            overall_minutes,
            size_number,
            size_text,
            size_note,
            _notes,
            main_image_id,
            created_at,
            updated_at,
            sync_version,
        ) = rec;

        let rec_editors: Vec<i64> = editors
            .iter()
            .filter(|(rid, _)| *rid == id)
            .map(|(_, uid)| *uid)
            .collect();
        let rec_viewers: Vec<i64> = viewers
            .iter()
            .filter(|(rid, _)| *rid == id)
            .map(|(_, uid)| *uid)
            .collect();
        let (editor_groups, viewer_groups) = split_group_roles(
            group_shares
                .iter()
                .filter(|(rid, _, _)| *rid == id)
                .map(|(_, gid, role)| (*gid, role.clone()))
                .collect(),
        );
        let rec_tags: Vec<String> = tags
            .iter()
            .filter(|(rid, _)| *rid == id)
            .map(|(_, tag)| tag.clone())
            .collect();

        let (my_role, my_access_since) = access
            .get(&id)
            .map(|(role, since)| (*role, Some(since.to_rfc3339())))
            .unwrap_or_default();

        data.push(RecipePreview {
            id,
            owner: owner_id,
            editors: rec_editors,
            viewers: rec_viewers,
            editor_groups,
            viewer_groups,
            name,
            tags: rec_tags,
            source,
            rating: ratings
                .iter()
                .filter(|(rid, _, _)| *rid == id)
                .map(|&(_, user, quarters)| UserRating::from_quarters(user, quarters))
                .collect(),
            time: time_display,
            work_minutes,
            overall_minutes,
            size_number,
            size_text,
            size_note,
            main_image: main_image_id.and_then(|id| image_map.get(&id).cloned()),
            created_at: Some(created_at.to_rfc3339()),
            updated_at: Some(updated_at.to_rfc3339()),
            sync_version,
            my_access_since,
            my_role,
            category_share: category_shares.get(&id).copied(),
        });
    }

    // Stop emitting cursors at the page ceiling, otherwise a client following
    // them would be pinned to the last allowed page and loop forever.
    let cursor = if has_more && page < MAX_PAGE {
        Some((page + 1).to_string())
    } else {
        None
    };

    Ok(PaginatedResponse {
        data,
        cursor,
        total: Some(total),
    })
}

async fn list_recipes(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Query(pagination): Query<PaginationQuery>,
) -> Result<Json<PaginatedResponse<RecipePreview>>, AppError> {
    let search_query = RecipeSearchQuery::default();
    let res = fetch_recipes(&state, user_id, pagination, search_query).await?;
    Ok(Json(res))
}

async fn search_recipes(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Query(pagination): Query<PaginationQuery>,
    query: Option<Json<RecipeSearchQuery>>,
) -> Result<Json<PaginatedResponse<RecipePreview>>, AppError> {
    let query = query.map(|q| q.0).unwrap_or_default();
    let res = fetch_recipes(&state, user_id, pagination, query).await?;
    Ok(Json(res))
}
