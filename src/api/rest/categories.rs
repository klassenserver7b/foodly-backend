//! Categories of the requesting user, their own and those shared with them.
//! Who may do what follows their role on the category (view
//! `category_access`): strangers get 404, participants 403 for what only the
//! owner may do. Sharing is in [`super::category_sharing`], links are in
//! [`super::category_links`].
use super::{category_links, category_sharing};
use crate::api::rest::recipes::public_links::LINK_ACTIVE;
use crate::api::rest::recipes::{MAX_PAGE, PaginatedResponse};
use crate::models::category::{
    Category, CategoryOrderPair, CategoryOrderResponse, CreateCategory, ReorderCategories,
    UpdateCategoryRecipes,
};
use crate::models::recipe::RecipeRole;
use crate::schema::{category_access, category_active_recipes};
use crate::{AppState, error::AppError};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    routing::{get, put},
};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use crate::schema::user_categories;
use crate::schema::user_category_recipes;

/// Row shape for the raw access-check count query (`QueryableByName` is
/// required by `diesel::sql_query`, which cannot deserialize into tuples).
#[derive(Debug, QueryableByName)]
struct CountRow {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    count: i64,
}

/// Row shape for the bulk reorder `UPDATE ... RETURNING` query.
#[derive(Debug, QueryableByName)]
struct ReorderedRow {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    id: i64,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    sort_order: i32,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/",
            get(list_categories)
                .layer(axum::middleware::from_fn(
                    crate::api::rest::etag::conditional_get,
                ))
                .post(create_category),
        )
        .route("/order", put(reorder_categories))
        .route("/{id}", put(update_category).delete(delete_category))
        .route("/{id}/recipes", put(update_category_recipes))
        .merge(category_links::router())
        .merge(category_sharing::router())
}

#[derive(Debug, serde::Deserialize)]
struct ListQuery {
    page: Option<i64>,
    limit: Option<i64>,
    /// `shared` adds the categories shared with the user. Without it the list
    /// has only their own: older apps would offer the others for editing.
    include: Option<String>,
}

async fn list_categories(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Query(query): Query<ListQuery>,
) -> Result<Json<PaginatedResponse<Category>>, AppError> {
    let include_shared = match query.include.as_deref() {
        None => false,
        Some("shared") => true,
        Some(other) => {
            return Err(AppError::Unprocessable(format!(
                "include must be shared (got {other:?})"
            )));
        }
    };
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let page = query.page.unwrap_or(1).clamp(1, MAX_PAGE);
    let offset = (page - 1) * limit;

    let mut conn = state.pool.get().await?;
    let selection = Selection {
        include_shared,
        id: None,
        limit: limit + 1,
        offset,
    };
    let mut data = load_categories(&mut conn, u_id, selection).await?;

    let has_more = data.len() > limit as usize;
    if has_more {
        data.pop();
    }

    // Stop emitting cursors at the page ceiling, otherwise a client following
    // them would be pinned to the last allowed page and loop forever.
    let cursor = if has_more && page < MAX_PAGE {
        Some((page + 1).to_string())
    } else {
        None
    };

    Ok(Json(PaginatedResponse {
        data,
        cursor,
        total: None,
    }))
}

/// Which of the user's categories [`load_categories`] returns.
struct Selection {
    include_shared: bool,
    id: Option<i64>,
    limit: i64,
    offset: i64,
}

#[derive(QueryableByName)]
struct CategoryRow {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    id: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    user_id: i64,
    #[diesel(sql_type = diesel::sql_types::Text)]
    name: String,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    sort_order: i32,
    #[diesel(sql_type = diesel::sql_types::Text)]
    color: String,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    color_light: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    color_dark: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Text)]
    role: String,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    shared: bool,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    has_public_link: bool,
}

/// The user's categories in their order. One shared with them that they have
/// not sorted yet comes last.
async fn load_categories(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    selection: Selection,
) -> Result<Vec<Category>, AppError> {
    let rows: Vec<CategoryRow> = diesel::sql_query(format!(
        "SELECT c.id, c.user_id, c.name, COALESCE(m.sort_order, 0) AS sort_order,
                c.color, c.color_light, c.color_dark, m.role,
                (EXISTS (SELECT 1 FROM user_category_members s WHERE s.category_id = c.id)
                 OR EXISTS (SELECT 1 FROM user_category_groups s WHERE s.category_id = c.id)) AS shared,
                EXISTS (SELECT 1 FROM category_public_links l
                        WHERE l.category_id = c.id AND {LINK_ACTIVE}) AS has_public_link
         FROM (
             SELECT id, sort_order, 'owner' AS role FROM user_categories WHERE user_id = $1
             UNION ALL
             SELECT a.category_id, COALESCE(p.sort_order, {NEXT_POSITION}), a.role
             FROM category_access a
             LEFT JOIN user_category_positions p ON p.category_id = a.category_id AND p.user_id = $1
             WHERE $2 AND a.user_id = $1 AND a.role <> 'owner'
         ) m
         JOIN user_categories c ON c.id = m.id
         WHERE $3::bigint IS NULL OR c.id = $3
         ORDER BY m.sort_order, c.id
         LIMIT $4 OFFSET $5"
    ))
    .bind::<diesel::sql_types::BigInt, _>(u_id)
    .bind::<diesel::sql_types::Bool, _>(selection.include_shared)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::BigInt>, _>(selection.id)
    .bind::<diesel::sql_types::BigInt, _>(selection.limit)
    .bind::<diesel::sql_types::BigInt, _>(selection.offset)
    .load(conn)
    .await?;

    // What the owner cannot pass on (`rank` is `NULL`) is only there for them.
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let recipes: Vec<(i64, i64, i64, Option<i32>)> = category_active_recipes::table
        .filter(category_active_recipes::category_id.eq_any(&ids))
        .filter(
            category_active_recipes::rank
                .is_not_null()
                .or(category_active_recipes::owner_id.eq(u_id)),
        )
        .order((
            category_active_recipes::category_id.asc(),
            category_active_recipes::position.asc(),
            category_active_recipes::recipe_id.asc(),
        ))
        .select((
            category_active_recipes::category_id,
            category_active_recipes::recipe_id,
            category_active_recipes::added_by,
            category_active_recipes::rank,
        ))
        .load(conn)
        .await?;

    rows.into_iter()
        .map(|row| {
            let of = |keep: fn(i64, i64, Option<i32>) -> bool| -> Vec<i64> {
                recipes
                    .iter()
                    .filter(|(c_id, _, added_by, rank)| {
                        *c_id == row.id && keep(u_id, *added_by, *rank)
                    })
                    .map(|(_, r_id, _, _)| *r_id)
                    .collect()
            };
            Ok(Category {
                recipes: of(|_, _, _| true),
                my_recipes: of(|me, added_by, _| added_by == me),
                private_recipes: of(|_, _, rank| rank.is_none()),
                id: row.id,
                user: row.user_id,
                name: row.name,
                order: row.sort_order,
                color: row.color,
                color_light: row.color_light,
                color_dark: row.color_dark,
                my_role: stored_role(&row.role)?,
                shared: row.shared,
                has_public_link: row.has_public_link,
            })
        })
        .collect()
}

fn stored_role(role: &str) -> Result<RecipeRole, AppError> {
    RecipeRole::from_db(role)
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("unknown category role {role:?}")))
}

/// The user's role on the category, 404 without any.
pub(super) async fn category_role(
    conn: &mut AsyncPgConnection,
    id: i64,
    u_id: i64,
) -> Result<RecipeRole, AppError> {
    let role: String = category_access::table
        .filter(category_access::category_id.eq(id))
        .filter(category_access::user_id.eq(u_id))
        .select(category_access::role)
        .first(conn)
        .await
        .optional()?
        .ok_or_else(not_found)?;
    stored_role(&role)
}

/// Locks the category until the transaction ends, so changes of its list, its
/// shares and its owner apply one after the other, and returns the user's role
/// as it is then.
pub(super) async fn lock_category(
    conn: &mut AsyncPgConnection,
    id: i64,
    u_id: i64,
) -> Result<RecipeRole, AppError> {
    user_categories::table
        .filter(user_categories::id.eq(id))
        .select(user_categories::id)
        .for_no_key_update()
        .first::<i64>(conn)
        .await
        .optional()?
        .ok_or_else(not_found)?;
    category_role(conn, id, u_id).await
}

/// [`lock_category`] for what only the owner may do: 403 for participants.
pub(super) async fn lock_as_owner(
    conn: &mut AsyncPgConnection,
    id: i64,
    u_id: i64,
) -> Result<(), AppError> {
    only_owner(lock_category(conn, id, u_id).await?)
}

/// 403 for participants.
pub(super) const fn only_owner(role: RecipeRole) -> Result<(), AppError> {
    match role {
        RecipeRole::Owner => Ok(()),
        _ => Err(AppError::Forbidden),
    }
}

fn not_found() -> AppError {
    AppError::NotFound("Category not found".into())
}

/// SQL: the position after the last one of user `$1`, over their own
/// categories and the shared ones they sorted.
pub(super) const NEXT_POSITION: &str = "(SELECT COALESCE(max(sort_order), -1) + 1 FROM (
    SELECT sort_order FROM user_categories WHERE user_id = $1
    UNION ALL SELECT sort_order FROM user_category_positions WHERE user_id = $1) positions)";

/// Non-empty name and color; name and colors at most
/// [`MAX_TITLE_CHARS`](crate::services::validation::MAX_TITLE_CHARS) characters.
fn validate_category(payload: &CreateCategory) -> Result<(), AppError> {
    use crate::services::validation::{MAX_TITLE_CHARS, check_max_chars, check_opt_max_chars};

    if payload.name.is_empty() {
        return Err(AppError::Unprocessable("Name cannot be empty".into()));
    }
    if payload.color.is_empty() {
        return Err(AppError::Unprocessable("Color cannot be empty".into()));
    }
    check_max_chars("name", &payload.name, MAX_TITLE_CHARS)?;
    check_max_chars("color", &payload.color, MAX_TITLE_CHARS)?;
    check_opt_max_chars(
        "colorLight",
        payload.color_light.as_deref(),
        MAX_TITLE_CHARS,
    )?;
    check_opt_max_chars("colorDark", payload.color_dark.as_deref(), MAX_TITLE_CHARS)
}

async fn create_category(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(payload): Json<CreateCategory>,
) -> Result<Json<Category>, AppError> {
    validate_category(&payload)?;

    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    #[derive(QueryableByName)]
    struct Created {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        id: i64,
    }
    let created: Created = diesel::sql_query(format!(
        "INSERT INTO user_categories (user_id, name, sort_order, color, color_light, color_dark)
         VALUES ($1, $2, {NEXT_POSITION}, $3, $4, $5) RETURNING id"
    ))
    .bind::<diesel::sql_types::BigInt, _>(u_id)
    .bind::<diesel::sql_types::Text, _>(payload.name)
    .bind::<diesel::sql_types::Text, _>(payload.color)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(payload.color_light)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(payload.color_dark)
    .get_result(&mut conn)
    .await?;

    let category = fetch_category(&mut conn, created.id, u_id).await?;
    Ok(Json(category))
}

async fn update_category(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<CreateCategory>,
) -> Result<Json<Category>, AppError> {
    validate_category(&payload)?;

    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    let category = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_as_owner(conn, id, u_id).await?;
            diesel::update(user_categories::table.filter(user_categories::id.eq(id)))
                .set((
                    user_categories::name.eq(payload.name),
                    user_categories::color.eq(payload.color),
                    user_categories::color_light.eq(payload.color_light),
                    user_categories::color_dark.eq(payload.color_dark),
                ))
                .execute(conn)
                .await?;
            fetch_category(conn, id, u_id).await
        })
        .await?;
    Ok(Json(category))
}

async fn delete_category(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(id): Path<i64>,
) -> Result<axum::http::StatusCode, AppError> {
    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    conn.transaction::<_, AppError, _>(async move |conn| {
        lock_as_owner(conn, id, u_id).await?;
        diesel::delete(user_categories::table.filter(user_categories::id.eq(id)))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;

    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Upper bound on the recipe IDs accepted in one update request, keeping the
/// single bulk INSERT's statement size bounded.
const MAX_RECIPE_IDS: usize = 500;

async fn update_category_recipes(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateCategoryRecipes>,
) -> Result<Json<Category>, AppError> {
    if payload.recipe_ids.len() > MAX_RECIPE_IDS {
        return Err(AppError::Unprocessable(format!(
            "recipeIds accepts at most {MAX_RECIPE_IDS} entries"
        )));
    }

    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    let category = conn
        .transaction::<_, AppError, _>(async |conn| {
            lock_as_owner(conn, id, u_id).await?;

            // Verify user has access to all recipes (any role in `recipe_access`).
            // Must run inside this transaction so a share revoked concurrently
            // cannot slip a mapping row in between the check and the INSERT.
            if !payload.recipe_ids.is_empty() {
                let r_ids: Vec<i64> = payload.recipe_ids.clone();

                let count = diesel::sql_query(
                    r"
                    SELECT COUNT(DISTINCT a.recipe_id) AS count
                    FROM recipe_access a
                    WHERE a.recipe_id = ANY($1) AND a.user_id = $2
                    ",
                )
                .bind::<diesel::sql_types::Array<diesel::sql_types::BigInt>, _>(&r_ids)
                .bind::<diesel::sql_types::BigInt, _>(u_id)
                .get_result::<CountRow>(conn)
                .await?;

                if count.count != r_ids.len() as i64 {
                    return Err(AppError::Unprocessable(
                        "One or more recipes not accessible".into(),
                    ));
                }
            }

            // Adding and removing each bump the `sync_version` of their recipes
            // in a shared category (036). Locking all of them in id order
            // first keeps two such requests from deadlocking.
            diesel::sql_query(
                "SELECT r.id FROM recipes r \
                 WHERE (EXISTS (SELECT 1 FROM user_category_members WHERE category_id = $1) \
                        OR EXISTS (SELECT 1 FROM user_category_groups WHERE category_id = $1)) \
                   AND (r.id = ANY($2) \
                        OR r.id IN (SELECT recipe_id FROM user_category_recipes WHERE category_id = $1)) \
                 ORDER BY r.id FOR NO KEY UPDATE OF r",
            )
            .bind::<diesel::sql_types::BigInt, _>(id)
            .bind::<diesel::sql_types::Array<diesel::sql_types::BigInt>, _>(&payload.recipe_ids)
            .execute(conn)
            .await?;

            // Only the differences: a recipe that stays keeps who added it
            // and when, which its access through the category depends on.
            diesel::delete(user_category_recipes::table)
                .filter(user_category_recipes::category_id.eq(id))
                .filter(diesel::dsl::not(
                    user_category_recipes::recipe_id.eq_any(&payload.recipe_ids),
                ))
                .execute(conn)
                .await?;
            diesel::sql_query(
                "INSERT INTO user_category_recipes (category_id, recipe_id, position, added_by) \
                 SELECT $1, v.id, v.ord - 1, $3 \
                 FROM unnest($2::bigint[]) WITH ORDINALITY AS v(id, ord) \
                 ON CONFLICT (category_id, recipe_id) DO UPDATE SET position = EXCLUDED.position \
                 WHERE user_category_recipes.position <> EXCLUDED.position",
            )
            .bind::<diesel::sql_types::BigInt, _>(id)
            .bind::<diesel::sql_types::Array<diesel::sql_types::BigInt>, _>(&payload.recipe_ids)
            .bind::<diesel::sql_types::BigInt, _>(u_id)
            .execute(conn)
            .await?;

            fetch_category(conn, id, u_id).await
        })
        .await?;

    Ok(Json(category))
}

/// Upper bound on the category IDs accepted in one reorder request.
/// The handler updates all rows in a single statement, so the cap keeps
/// the statement (and its bound arrays) reasonably small.
const MAX_REORDER_IDS: usize = 100;

async fn reorder_categories(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(payload): Json<ReorderCategories>,
) -> Result<Json<CategoryOrderResponse>, AppError> {
    if payload.category_ids.len() > MAX_REORDER_IDS {
        return Err(AppError::Unprocessable(format!(
            "categoryIds accepts at most {MAX_REORDER_IDS} entries"
        )));
    }

    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    let ids: Vec<i64> = payload.category_ids;
    let ords: Vec<i32> = (0..ids.len() as i32).collect();

    // One statement instead of one per category. The owner's position is in the
    // category, that of a participant in their own row; ids of categories the
    // user does not see are ignored. A repeated id counts once, at its first
    // place. `uc.user_id` is checked again after waiting for a transfer, unlike
    // `v.role`: the new owner's position stays theirs.
    let mut rows = diesel::sql_query(
        r"
        WITH v AS (
            SELECT t.id, min(t.ord) AS ord, a.role
            FROM unnest($1::bigint[], $2::int[]) AS t(id, ord)
            JOIN category_access a ON a.category_id = t.id AND a.user_id = $3
            GROUP BY t.id, a.role
        ), own AS (
            UPDATE user_categories AS uc SET sort_order = v.ord
            FROM v WHERE uc.id = v.id AND uc.user_id = $3
            RETURNING uc.id, uc.sort_order
        ), shared AS (
            INSERT INTO user_category_positions (user_id, category_id, sort_order)
            SELECT $3, v.id, v.ord FROM v WHERE v.role <> 'owner'
            ON CONFLICT (user_id, category_id) DO UPDATE SET sort_order = EXCLUDED.sort_order
            RETURNING category_id, sort_order
        )
        SELECT id, sort_order FROM own UNION ALL SELECT category_id, sort_order FROM shared
        ",
    )
    .bind::<diesel::sql_types::Array<diesel::sql_types::BigInt>, _>(&ids)
    .bind::<diesel::sql_types::Array<diesel::sql_types::Integer>, _>(&ords)
    .bind::<diesel::sql_types::BigInt, _>(u_id)
    .get_results::<ReorderedRow>(&mut conn)
    .await?;

    // RETURNING has no defined row order; `sort_order` carries the payload
    // position, so sorting by it restores the caller's ordering.
    rows.sort_by_key(|row| row.sort_order);

    let data = rows
        .into_iter()
        .map(|row| CategoryOrderPair {
            id: row.id,
            order: row.sort_order,
        })
        .collect();

    Ok(Json(CategoryOrderResponse { data }))
}

/// One category as the user sees it, 404 when they do not.
pub(super) async fn fetch_category(
    conn: &mut AsyncPgConnection,
    id: i64,
    u_id: i64,
) -> Result<Category, AppError> {
    let selection = Selection {
        include_shared: true,
        id: Some(id),
        limit: 1,
        offset: 0,
    };
    load_categories(conn, u_id, selection)
        .await?
        .pop()
        .ok_or_else(not_found)
}
